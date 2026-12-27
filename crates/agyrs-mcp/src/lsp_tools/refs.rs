//! A single file may locate a symbol while also limiting the reference results.

use super::{
    ResolvedLspTarget, SemanticRefsArgs, read_text_for_lsp, resolve_path_in_allowed_roots,
};
use crate::ipc::broker::{self, Semantic};
use crate::lsp_pos::{has_definition, resolve_pos0};
use agyrs_analyze::SymbolRefsRequest;
use agyrs_core::args::parse_strict_optional_bool;
use agyrs_core::budget::{clamp_tool_output_to_wire_bytes, enforce_char_and_byte_budget};
use agyrs_core::continuation::{omit_for_budget, overhead};
use agyrs_core::lang::is_test_path;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use agyrs_core::spill::exceeds_wire_budget;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_lsp::{LspError, LspLocation, LspManager};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Keep the cursor bound to the same text on both the broker and local paths.
pub(super) async fn query_references(
    manager: &LspManager,
    target: &ResolvedLspTarget<'_>,
    include_declaration: bool,
    remaining: Duration,
) -> Result<(String, Vec<LspLocation>), LspError> {
    let budget = remaining.min(Duration::from_secs(120));
    let revision = agyrs_core::rev::content_rev(&target.source_text);
    let op = Semantic::References {
        position: target.pos0,
        revision: revision.clone(),
        include_declaration,
        budget,
    };
    if let Some(reply) = broker::semantic(manager, target.boundary_root, &target.abs_path, op).await
    {
        return reply;
    }
    manager
        .references_at_checked(
            &target.abs_path,
            (target.pos0, Some(&revision)),
            include_declaration,
            target.boundary_root,
            Some(budget),
        )
        .await
}

pub(super) struct ReferenceScope {
    pub(super) paths: Vec<String>,
    pub(super) exclude_tests: bool,
    canonical: Vec<PathBuf>,
}

impl ReferenceScope {
    pub(super) fn resolve(
        args: &SemanticRefsArgs,
        cwd: &Path,
        roots: &[PathBuf],
    ) -> Result<Self, ToolOutput> {
        let paths = SymbolRefsRequest::parse_paths(args.paths.as_ref())?;
        let exclude_tests =
            parse_strict_optional_bool(args.exclude_tests.as_ref(), "exclude_tests")
                .map_err(ToolOutput::err)?
                .unwrap_or(false);
        let mut canonical = Vec::with_capacity(paths.len());
        for raw in &paths {
            let (path, _) =
                resolve_path_in_allowed_roots(raw, cwd, roots).map_err(ToolOutput::err)?;
            if !path.is_file() && !path.is_dir() {
                return Err(ToolOutput::err(format!(
                    "Error: invalid search path: {raw}"
                )));
            }
            canonical.push(canonicalize_best_effort(&path));
        }
        Ok(Self {
            paths,
            exclude_tests,
            canonical,
        })
    }

    pub(super) fn resolve_target<'a>(
        &self,
        args: &SemanticRefsArgs,
        cwd: &'a Path,
        roots: &'a [PathBuf],
        analyzer: &dyn AstAnalyzer,
    ) -> Result<Option<ResolvedLspTarget<'a>>, ToolOutput> {
        let single_file = match self.canonical.as_slice() {
            [file] if file.is_file() => Some(file),
            _ => None,
        };
        let raw = match args.path.as_deref() {
            Some(path) => path,
            None if single_file.is_some() => &self.paths[0],
            None => return Ok(None),
        };
        let (abs_path, boundary_root) =
            resolve_path_in_allowed_roots(raw, cwd, roots).map_err(ToolOutput::err)?;
        let source_text = read_text_for_lsp(&abs_path).map_err(ToolOutput::err)?;
        let (pos0, detected_symbol) = match resolve_pos0(
            &abs_path,
            &source_text,
            args.line,
            args.character,
            args.symbol.as_deref(),
            analyzer,
        ) {
            Ok(position) => position,
            Err(err) => {
                // Only a symbol probe in the scoped file can legitimately miss.
                if args.line.is_none()
                    && let Some(symbol) = args.symbol.as_deref()
                    && single_file.is_some_and(|file| *file == canonicalize_best_effort(&abs_path))
                    && !has_definition(
                        &abs_path,
                        &analyzer.extract_symbols_from_str(&abs_path, &source_text),
                        symbol,
                    )
                {
                    return Ok(None);
                }
                return Err(ToolOutput::err(err));
            }
        };
        Ok(Some(ResolvedLspTarget {
            abs_path,
            boundary_root,
            source_text,
            pos0,
            detected_symbol,
        }))
    }

    pub(super) fn infer_definition(
        &mut self,
        args: &mut SemanticRefsArgs,
        target: &ResolvedLspTarget<'_>,
        analyzer: &dyn AstAnalyzer,
    ) {
        if args.def_file.is_some() {
            return;
        }
        if let Some(symbol) = args.symbol.as_deref().or(target.detected_symbol.as_deref())
            && has_definition(
                &target.abs_path,
                &analyzer.extract_symbols_from_str(&target.abs_path, &target.source_text),
                symbol,
            )
        {
            args.def_file = args.path.as_ref().or(self.paths.first()).cloned();
        }
        // A standalone `paths` file with a declaration or cursor is a target.
        // `path` plus `paths` always encodes an explicit scope, including CLI --scope.
        if args.path.is_none() && (args.def_file.is_some() || args.line.is_some()) {
            self.paths.clear();
            self.canonical.clear();
        }
    }

    pub(super) fn filter_locations(&self, locations: &mut Vec<LspLocation>, roots: &[PathBuf]) {
        // parse_reference_locations already canonicalizes each LSP URI.
        if !self.canonical.is_empty() {
            locations.retain(|loc| {
                self.canonical
                    .iter()
                    .any(|scope| rel_posix_under(scope, &loc.path).is_some())
            });
        }
        if self.exclude_tests {
            // An ancestor named "test" outside the owning workspace is irrelevant.
            let mut roots: Vec<_> = roots
                .iter()
                .map(|root| canonicalize_best_effort(root))
                .collect();
            roots.sort_by_key(|root| std::cmp::Reverse(root.components().count()));
            locations.retain(|loc| {
                let relative = roots
                    .iter()
                    .find_map(|root| rel_posix_under(root, &loc.path));
                // External dependencies have no known root. Only the file name
                // itself can identify them as tests.
                !relative
                    .as_deref()
                    .map(Path::new)
                    .or_else(|| loc.path.file_name().map(Path::new))
                    .is_some_and(is_test_path)
            });
        }
    }
}

pub(super) fn render_fallback(
    mut out: ToolOutput,
    fallback_reason: &str,
    max_chars: Option<usize>,
    cfg: &ToolRuntimeConfig,
) -> ToolOutput {
    out.text.insert_str(
        0,
        &format!("[static] [fallback: tree-sitter symbol_refs; {fallback_reason}]\n"),
    );
    if out.is_error {
        return out;
    }
    // The static renderer accounts for hits, but the fallback label and MCP
    // envelope also consume the caller's budget. Preserve its scan evidence.
    if out
        .structured_content
        .as_ref()
        .is_some_and(|data| data["complete"] == false)
    {
        out.text.insert_str(0, "[partial] ");
    }
    let bytes = cfg.inline_max_bytes;
    let chars = max_chars.unwrap_or(bytes);
    let wire_overflow = cfg.spill_enabled
        && out.structured_content.as_ref().is_some_and(|data| {
            exceeds_wire_budget(&out.text, bytes.saturating_sub(overhead(data)))
        });
    if out.text.len() > bytes || out.text.chars().count() > chars || wire_overflow {
        if let Some(data) = &mut out.structured_content {
            omit_for_budget(data);
        }
        if !out.text.starts_with("[partial] ") {
            out.text.insert_str(0, "[partial] ");
        }
        if cfg.spill_enabled {
            // The wire notice can replace a few multibyte characters with more ASCII characters.
            out = clamp_tool_output_to_wire_bytes(out, bytes);
        }
        out.text = enforce_char_and_byte_budget(&out.text, chars, bytes);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::render_fallback;
    use agyrs_core::{ToolOutput, ToolRuntimeConfig};
    use serde_json::json;

    #[test]
    fn render_fallback_preserves_partial_marker_for_already_incomplete_reports_and_skips_errors() {
        let cfg = ToolRuntimeConfig {
            inline_max_bytes: 1024,
            spill_enabled: true,
            ..Default::default()
        };
        let partial = ToolOutput {
            text: "Symbol Refs: marker (1/5 hits)\n- refs.ts:2  marker() [call]\n".to_string(),
            is_error: false,
            structured_content: Some(json!({
                "complete": false,
                "scan_complete": true,
                "results_omitted": true,
                "remaining": null,
                "reasons": ["max_results"],
            })),
        };
        let rendered = render_fallback(partial, "LSP disabled", Some(400), &cfg);
        assert!(
            rendered.text.starts_with(
                "[partial] [static] [fallback: tree-sitter symbol_refs; LSP disabled]\n"
            ),
            "{}",
            rendered.text
        );
        assert_eq!(
            rendered.structured_content.unwrap()["reasons"],
            json!(["max_results"])
        );

        let err = ToolOutput::err("Error: path does not exist: missing.ts");
        let rendered_err = render_fallback(err, "LSP disabled", Some(64), &cfg);
        assert!(rendered_err.is_error);
        assert!(
            !rendered_err.text.starts_with("[partial] "),
            "{}",
            rendered_err.text
        );
    }
}

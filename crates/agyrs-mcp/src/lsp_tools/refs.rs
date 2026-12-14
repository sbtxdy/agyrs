//! A single file may locate a symbol while also limiting the reference results.

use super::{
    ResolvedLspTarget, SemanticRefsArgs, read_text_for_lsp, resolve_path_in_allowed_roots,
};
use crate::lsp_pos::{has_definition, resolve_pos0};
use agyrs_analyze::SymbolRefsRequest;
use agyrs_core::args::parse_strict_optional_bool;
use agyrs_core::lang::is_test_path;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use agyrs_core::{AstAnalyzer, ToolOutput};
use agyrs_lsp::LspLocation;
use std::path::{Path, PathBuf};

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

    pub(super) fn filter_locations(&self, locations: &mut Vec<LspLocation>) {
        if self.canonical.is_empty() && !self.exclude_tests {
            return;
        }
        // parse_reference_locations already canonicalizes each LSP URI.
        locations.retain(|location| {
            let path = &location.path;
            (!self.exclude_tests || !is_test_path(path))
                && (self.canonical.is_empty()
                    || self
                        .canonical
                        .iter()
                        .any(|scope| rel_posix_under(scope, path).is_some()))
        });
    }
}

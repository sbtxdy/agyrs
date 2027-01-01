mod impact;
mod overview;
mod rank;

#[cfg(test)]
mod overview_tests;
#[cfg(test)]
mod profile_tests;
#[cfg(test)]
mod retrieval_tests;

use crate::dep_graph::SourceVersions;
use crate::diff_impact::callers_filter::collect_rust_inline_test_ranges;
use crate::refs::{discover_definitions, parse_symbol_query};
use crate::workspace_io::{
    DualBudget, WalkedFile, compute_analyze_budget, read_current_text, reject_unknown_keys,
    resolve_canonical_paths, validate_checked_cwd, walk_repo_files,
};
use crate::workspace_io::{MAX_CALLER_SCAN_FILES as MAX_FILES, Report};
use agyrs_core::continuation::Coverage;
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::{is_code_file_for_callers, is_test_path};
use agyrs_core::paths::rel_posix_under;
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, AstBundleRequest, OutlineSymbol, ToolOutput, ToolRuntimeConfig};
use rank::{Group, Query};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_DISPLAY_DEFS: usize = 8;

struct Context<'a> {
    root: &'a Path,
    analyzer: &'a dyn AstAnalyzer,
    engine: Option<&'a WorkspaceEngine>,
    deadline: Instant,
    request: &'a tokio::sync::oneshot::Sender<()>,
    incomplete: bool,
    missing_grammars: BTreeSet<&'static str>,
    last_source: Option<Source>,
    borrowed: rank::BorrowedSources,
    verified: SourceVersions,
    candidate_coverage: Coverage,
    impact_coverage: Coverage,
    budget: DualBudget,
}

type Sections = Vec<(&'static str, Vec<String>)>;
const LOCAL_CLUES: &str = "Local clues";

struct Owner {
    name: String,
    line: usize,
    free: bool,
    test: bool,
}

struct Source {
    fingerprint: FileFingerprint,
    path: PathBuf,
    text: String,
    symbols: Arc<[OutlineSymbol]>,
    inline_tests: Vec<(usize, usize)>,
}

fn enclosing(symbols: &[OutlineSymbol], line: usize) -> Option<(&OutlineSymbol, bool)> {
    let symbol = symbols
        .iter()
        .find(|symbol| (symbol.start_line..=symbol.end_line).contains(&line))?;
    if let Some((child, method)) = enclosing(&symbol.children, line) {
        Some((
            child,
            method || matches!(symbol.kind.as_str(), "impl" | "trait"),
        ))
    } else {
        Some((symbol, false))
    }
}

impl Context<'_> {
    fn expired(&self) -> bool {
        self.request.is_closed() || Instant::now() >= self.deadline
    }

    fn symbols(
        &self,
        path: &Path,
        fingerprint: FileFingerprint,
        source: &str,
    ) -> Option<Arc<[OutlineSymbol]>> {
        if let Some(engine) = self.engine {
            engine
                .ast_cache()
                .get_or_compute_bundle_canonical(
                    path,
                    fingerprint,
                    source,
                    self.analyzer,
                    AstBundleRequest {
                        symbols: true,
                        ..Default::default()
                    },
                )
                .symbols
        } else {
            Some(self.analyzer.extract_symbols_from_str(path, source).into())
        }
    }

    fn source(&mut self, path: &Path) -> Option<&Source> {
        if self.expired() {
            self.incomplete = true;
            return None;
        }
        if self
            .last_source
            .as_ref()
            .is_none_or(|source| source.path != path)
        {
            let Some((text, fingerprint)) = read_current_text(path, MAX_FILE_BYTES, None) else {
                self.incomplete = true;
                return None;
            };
            let normalized = normalize_crlf_cow(&text);
            let symbols = self.symbols(path, fingerprint, &normalized)?;
            let inline_tests = if path.extension().is_some_and(|ext| ext == "rs") {
                collect_rust_inline_test_ranges(&symbols, &normalized.lines().collect::<Vec<_>>())
            } else {
                Vec::new()
            };
            let text = match normalized {
                std::borrow::Cow::Borrowed(_) => text.into_owned(),
                std::borrow::Cow::Owned(source) => source,
            };
            self.last_source = Some(Source {
                fingerprint,
                path: path.into(),
                text,
                symbols,
                inline_tests,
            });
        }
        self.last_source.as_ref()
    }

    fn owner(&mut self, path: &Path, line: usize) -> Option<Owner> {
        let external_test = rel_posix_under(self.root, path)
            .as_deref()
            .map(Path::new)
            .or_else(|| path.file_name().map(Path::new))
            .is_some_and(is_test_path);
        let source = self.source(path)?;
        let (symbol, method) = enclosing(&source.symbols, line)?;
        let test = external_test
            || source
                .inline_tests
                .iter()
                .any(|&(start, end)| (start..=end).contains(&line));
        Some(Owner {
            name: symbol.name.clone(),
            line: symbol.decl_line_or_start(),
            free: path.extension().is_some_and(|ext| ext == "rs") && symbol.kind == "fn" && !method,
            test,
        })
    }

    fn sections(&mut self, files: &[WalkedFile], query: &Query) -> Sections {
        // Rank borrowed text provisionally. The reverse graph must check live
        // versions after sync anyway, so use that observation for both readers.
        self.borrowed = rank::cached_sources(self, files);
        let incomplete = self.incomplete;
        let missing = self.missing_grammars.clone();
        let (mut result, direct) = self.search_sections(files, query);
        if rank::retain_current_sources(self, files) {
            return result;
        }
        // Both the deadline fallback and the retry discard the first impact scan.
        self.candidate_coverage = Coverage::default();
        self.impact_coverage = Coverage::default();
        if self.expired() {
            // Only direct implementation hits were independently checked by
            // source(). A stale document can invalidate every inferred link.
            self.incomplete = true;
            result.truncate(1);
            let mut confirmed = direct.into_iter();
            result[0].1.retain(|_| confirmed.next().unwrap_or(false));
            return result;
        }

        // A changed source can alter even unrelated scores and local links.
        // Recompute once, reading only the missing and changed files from disk.
        self.verified.clear();
        self.last_source = None;
        self.missing_grammars = missing;
        self.incomplete = incomplete;
        self.search_sections(files, query).0
    }

    fn search_sections(&mut self, files: &[WalkedFile], query: &Query) -> (Sections, Vec<bool>) {
        let (hits, clues) = rank::search(self, files, query);
        #[cfg(test)]
        profile_tests::mark("rerank", hits.len());
        self.ranked_sections(hits, clues)
    }

    fn ranked_sections(
        &mut self,
        mut hits: Vec<rank::Hit>,
        mut clues: Vec<String>,
    ) -> (Sections, Vec<bool>) {
        let mut code = Vec::new();
        let mut direct = Vec::new();
        let mut impact = impact::Impact::default();
        for hit in hits
            .iter_mut()
            .filter(|hit| hit.group == Group::Code)
            .take(3)
        {
            let path = self.root.join(&hit.path);
            // Preserve only observed text on deadline. A confirmed revision
            // mismatch must never be reported as a current location.
            let current = self
                .source(&path)
                .map(|source| content_rev(&source.text) == hit.revision);
            if current == Some(false) {
                self.incomplete = true;
                continue;
            }
            if self.expired() {
                self.incomplete = true;
                if !self.request.is_closed()
                    && let Some(clue) = hit.deadline_clue()
                {
                    clues.push(clue);
                }
                continue;
            }
            if current.is_none() {
                self.incomplete = true;
                continue;
            }
            let owner = self.owner(&path, hit.line);
            if owner.as_ref().is_some_and(|owner| owner.test) {
                hit.group = Group::Test;
                continue;
            }
            if code.is_empty() && hit.infer {
                #[cfg(test)]
                profile_tests::mark("evidence", 0);
                impact = self.impact(&hit.path, owner.as_ref(), None, false);
            }
            direct.push(hit.association.is_empty());
            code.push(hit.render(owner.map(|owner| (owner.name, owner.line))));
        }
        let group = |kind| {
            hits.iter()
                .filter(|hit| hit.group == kind)
                .take(2)
                .map(|hit| hit.render(None))
                .collect()
        };
        let sections = impact.sections(code, self, |sections| {
            // Reserve the slot in view_rev even if later queries find a direct match.
            sections.insert(1, (LOCAL_CLUES, clues));
            sections.extend([
                ("Rules", group(Group::Rule)),
                ("Related tests", group(Group::Test)),
                ("Docs", group(Group::Doc)),
            ]);
        });
        (sections, direct)
    }
}

fn hidden_on_first_read(title: &str, lines: &[String]) -> bool {
    lines.is_empty() && matches!(title, LOCAL_CLUES | crate::affected_tests::callers::TITLE)
}

fn full_report_fits(sections: &Sections, context: &Context<'_>) -> bool {
    let rev = content_rev("");
    let mut left = context.budget.sub(&rev);
    if !context.missing_grammars.is_empty() {
        left = left.sub(".").sub(&rev).sub("\n## Unavailable grammars");
        for name in &context.missing_grammars {
            left = left
                .sub("\n")
                .sub(&agyrs_core::lang::grammar_unavailable(name));
        }
    }
    for (title, lines) in sections {
        left = left.sub(".").sub(&rev);
        if hidden_on_first_read(title, lines) {
            continue;
        }
        left = left.sub("\n## ").sub(title);
        if lines.is_empty() {
            left = left.sub("\n(no matches)");
        }
        for line in lines {
            left = left.sub("\n").sub(line);
        }
    }
    left.fits("[static] [partial] Task context [view_rev:]")
}

/// Show a first example from each evidence group before spending a short
/// preview on additional callers. Keep continuation hints with their row.
fn evidence_preview(visible: Sections, budget: DualBudget) -> String {
    let mut primary = String::new();
    let mut secondary = String::new();
    let mut leads = String::new();
    let mut rest = String::new();
    for (title, lines) in visible {
        if !matches!(
            title,
            "Unavailable grammars"
                | "Implementation"
                | "Possible callers"
                | "Test callers"
                | LOCAL_CLUES
                | "Related tests"
        ) {
            secondary.push_str(&format!("\n## {title}\n{}", lines.join("\n")));
            continue;
        }
        primary.push_str(&format!("\n## {title}\n{}", lines.join("\n")));
        let keep = if title == "Unavailable grammars" {
            lines.len()
        } else {
            1
        };
        leads.push_str(&format!("\n## {title}\n{}", lines[..keep].join("\n")));
        if lines.len() > keep {
            rest.push_str(&format!("\n## More {title}\n{}", lines[keep..].join("\n")));
        }
    }
    if budget.fits_joined(&primary, &secondary, "") {
        return primary + &secondary;
    }
    if budget.fits(&primary) && !primary.is_empty() {
        return primary;
    }
    leads + &rest + &secondary
}

fn render(
    sections: Sections,
    scope: &str,
    previous: Option<&str>,
    context: &Context<'_>,
    budget: DualBudget,
) -> Report {
    let incomplete = context.incomplete || context.expired();
    let mut revs = vec![content_rev(scope)];
    let mut body = String::new();
    let mut visible = Vec::new();
    let mut prior = previous.unwrap_or_default().split('.');
    // Counts alone cannot identify changes to omitted locations.
    let mut coverage = context.impact_coverage.clone();
    let comparable = !incomplete && coverage.complete();
    let delta = comparable && prior.next() == Some(revs[0].as_str());
    for (title, lines) in sections {
        let section = format!(
            "\n## {title}\n{}",
            if lines.is_empty() {
                "(no matches)".to_owned()
            } else {
                lines.join("\n")
            }
        );
        let rev = content_rev(&section);
        let show = if delta {
            prior.next() != Some(&rev)
        } else {
            !hidden_on_first_read(title, &lines)
        };
        if show {
            if !delta && !lines.is_empty() {
                visible.push((title, lines));
            }
            body.push_str(&section);
        }
        revs.push(rev);
    }
    let status = if body.is_empty() {
        "Unchanged"
    } else if delta {
        "Changed sections"
    } else {
        "Task context"
    };
    let full = format!("{status} [view_rev:{}]{body}", revs.join("."));
    let remaining = budget.sub("[static] [partial] ");
    if comparable && remaining.fits(&full) {
        return Report {
            text: full,
            coverage,
        };
    }
    let mut header = status.to_owned();
    if incomplete {
        coverage.scan_gap("incomplete_scan");
        header.push_str(" [incomplete scan]");
    }
    // Dropping only the optional revision does not omit any results.
    let omission = if incomplete || comparable {
        ""
    } else {
        " [results omitted]"
    };
    if remaining.fits_joined(&header, omission, &body) {
        return Report {
            text: header + omission + &body,
            coverage,
        };
    }
    // A preview may drop entire sections before bounded() sees the text.
    coverage.omit("output_budget");
    header.push_str(" [omitted by budget]");
    // On a partial first read, spend the last bytes on evidence. A changed
    // section that became empty must still be delivered to delta readers.
    if !delta && !visible.is_empty() && !remaining.fits_joined(&header, &body, "") {
        body = evidence_preview(visible, remaining.sub(&header));
    }
    Report::bounded(header + &body, remaining, coverage)
}

pub(super) async fn run(
    args: Value,
    cwd: &Path,
    config: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let Some(map) = args.as_object() else {
        return ToolOutput::err("Expected task_context arguments.");
    };
    if let Err(error) = reject_unknown_keys(
        map,
        &[
            "cwd",
            "query",
            "symbol",
            "def_file",
            "since_rev",
            "max_chars",
        ],
        "task_context",
    ) {
        return error;
    }
    let query = match map.get("query") {
        None => None,
        Some(Value::String(raw)) => match Query::parse(raw) {
            Ok(query) => Some(query),
            Err(error) => return ToolOutput::err(error),
        },
        _ => return ToolOutput::err("Expected a non-empty 'query' string."),
    };
    #[cfg(test)]
    profile_tests::mark("parse", 0);
    let previous = match map.get("since_rev") {
        None => None,
        Some(Value::String(rev)) if rev.len() <= 256 => Some(rev.clone()),
        _ => return ToolOutput::err("Expected 'since_rev' from a task_context view_rev."),
    };
    let max_chars = match crate::workspace_io::parse_max_chars(map.get("max_chars")) {
        Ok(value) => value,
        Err(error) => return ToolOutput::err(error),
    };
    let root = match validate_checked_cwd(cwd) {
        Ok(path) => path,
        Err(error) => return error,
    };
    let symbol = match map.get("symbol") {
        None => None,
        Some(Value::String(raw)) if query.is_none() && raw.len() <= 512 => {
            match parse_symbol_query(raw) {
                Ok(symbol) => Some(symbol),
                Err(error) => return ToolOutput::err(error),
            }
        }
        _ => return ToolOutput::err("Use either 'query' or one 'symbol' (up to 512 bytes)."),
    };
    let explicit = match map.get("def_file") {
        None => None,
        Some(Value::String(file)) if symbol.is_some() && !file.trim().is_empty() => {
            let mut paths = match resolve_canonical_paths(std::slice::from_ref(file), &root) {
                Ok(paths) => paths,
                Err(error) => return ToolOutput::err(error),
            };
            let Some(path) = paths.pop().filter(|path| path.is_file()) else {
                return ToolOutput::err("Expected an existing 'def_file'.");
            };
            let Some(relative) = rel_posix_under(&root, &path) else {
                return ToolOutput::err("'def_file' is outside the workspace.");
            };
            if let Some(name) = agyrs_core::lang::missing_grammar(analyzer.as_ref(), &path) {
                return ToolOutput::err(agyrs_core::lang::grammar_unavailable(name));
            }
            Some((path, relative))
        }
        _ => return ToolOutput::err("'def_file' requires 'symbol' and a file path."),
    };
    let (budget, deadline) = compute_analyze_budget(&config, max_chars);
    // Dropping the waiting future closes the receiver even while Rayon is busy.
    let (request, _waiting) = tokio::sync::oneshot::channel::<()>();
    spawn_rayon(move || {
        #[cfg(test)]
        profile_tests::mark("setup", 0);
        let mut context = Context {
            request: &request,
            root: &root,
            analyzer: analyzer.as_ref(),
            engine: config.workspace_engine,
            deadline,
            incomplete: false,
            missing_grammars: BTreeSet::new(),
            last_source: None,
            borrowed: Default::default(),
            verified: Default::default(),
            candidate_coverage: Coverage::default(),
            impact_coverage: Coverage::default(),
            budget,
        };
        if request.is_closed() {
            return ToolOutput::err("Cancelled before task_context scan.");
        }
        let mut sections = if let Some(symbol) = symbol {
            let (defs, truncated, missing) = discover_definitions(
                &root,
                explicit
                    .as_ref()
                    .map(|(path, rel)| (path.as_path(), rel.as_str())),
                &symbol,
                analyzer.as_ref(),
                context.engine,
                deadline,
                true,
            );
            context.missing_grammars = missing;
            context.incomplete |= truncated;
            let mut code: Vec<_> = defs
                .iter()
                .take(MAX_DISPLAY_DEFS)
                .map(|def| {
                    format!(
                        "{}:{}  {}",
                        def.rel_path, def.start_line, def.qualified_name
                    )
                })
                .collect();
            if defs.len() > code.len() {
                context.impact_coverage.omit("definition_limit");
                let omitted = defs.len() - code.len();
                let noun = if omitted == 1 {
                    "definition"
                } else {
                    "definitions"
                };
                code.push(format!("+{omitted} more {noun}"));
            }
            match defs.as_slice() {
                [def] if !truncated => {
                    let owner = context.owner(&root.join(&def.rel_path), def.start_line);
                    context
                        .impact(&def.rel_path, owner.as_ref(), symbol.owner.as_deref(), true)
                        .sections(code, &mut context, |_| {})
                }
                [] => vec![("No matching definition", code)],
                _ => vec![("Ambiguous target: specify def_file or qualify symbol", code)],
            }
        } else {
            let files = walk_repo_files(&root, &root, MAX_FILES, deadline, |path, rel| {
                is_code_file_for_callers(path)
                    || if query.is_some() {
                        rank::is_document(rel)
                    } else {
                        overview::is_manifest(rel)
                    }
            });
            context.incomplete |= files.truncated;
            if let Some(query) = query {
                context
                    .missing_grammars
                    .extend(files.files.iter().filter_map(|file| {
                        agyrs_core::lang::missing_grammar(analyzer.as_ref(), &file.abs_path)
                    }));
                #[cfg(test)]
                profile_tests::mark("walk", files.files.len());
                context.sections(&files.files, &query)
            } else {
                vec![(
                    "Modules (source files), entries, local dependencies and test hints",
                    overview::modules(&mut context, &files.files),
                )]
            }
        };
        #[cfg(test)]
        profile_tests::mark("evidence", 0);
        if !context.missing_grammars.is_empty() {
            context.incomplete = true;
            let notes = context
                .missing_grammars
                .iter()
                .map(|name| agyrs_core::lang::grammar_unavailable(name))
                .collect();
            sections.insert(0, ("Unavailable grammars", notes));
        }
        let scope = format!(
            "{}\0{}\0{}\0{}",
            root.display(),
            args["query"],
            args["symbol"],
            args["def_file"]
        );
        let mut report = render(sections, &scope, previous.as_deref(), &context, budget);
        // A partial optional graph still has a stable rendered section for since_rev.
        report.coverage.merge(&context.candidate_coverage);
        if !context.missing_grammars.is_empty() {
            report.coverage.scan_gap("missing_grammar");
        }
        report.into_output()
    })
    .await
    .unwrap_or_else(|| ToolOutput::err("Internal error: task_context worker panicked."))
}

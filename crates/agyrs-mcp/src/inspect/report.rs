use super::{Context, Mode, Target, display_rel_path, inspection, read_text_for_lsp};
use crate::ipc::broker::index::{Lookup, Usage};
use crate::lsp_pos::{call_tokens, masked_source, outline_short_member as short_name};
use agyrs_analyze::inspection::SiteKind;
use agyrs_core::budget::{enforce_char_and_byte_budget, fit_sections};
use agyrs_core::continuation::Coverage;
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::{FileLang, detect_file_lang, symbol_name_eq};
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::rev::content_rev;
use agyrs_core::{OutlineSymbol, ToolOutput, spill};
use agyrs_lsp::{InspectionSite, LspError, LspInspection};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

struct Definition {
    path: PathBuf,
    line: usize,
    start: usize,
    end: usize,
    free: bool,
    revision: String,
    header: String,
    source: String,
    section: String,
    missing_grammars: Vec<String>,
}

fn enclosing<'a>(
    symbols: &'a [OutlineSymbol],
    line: usize,
    predicate: &impl Fn(&OutlineSymbol) -> bool,
) -> Option<&'a OutlineSymbol> {
    symbols
        .iter()
        .filter(|sym| (sym.start_line..=sym.end_line).contains(&line))
        .filter_map(|sym| {
            enclosing(&sym.children, line, predicate).or_else(|| predicate(sym).then_some(sym))
        })
        .min_by_key(|sym| sym.end_line.saturating_sub(sym.start_line))
}

fn matches_site(site: &InspectionSite, source: &str, name: &str) -> bool {
    let Some(line) = source.lines().nth(site.line.saturating_sub(1)) else {
        return false;
    };
    let (before, rest) = line.split_at(site.byte_column0(line));
    let is_ident = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '$');
    !name.is_empty()
        && !before.ends_with(is_ident)
        && rest
            .strip_prefix(name)
            .is_some_and(|after| !after.starts_with(is_ident))
}

fn function_like(sym: &OutlineSymbol) -> bool {
    matches!(
        sym.kind.as_str(),
        "fn" | "func" | "function" | "method" | "def" | "test" | "constructor" | "lambda"
    )
}

pub(super) fn hint_range(symbols: &[OutlineSymbol], line: usize) -> (usize, usize) {
    enclosing(symbols, line, &function_like)
        .map_or((line, line), |symbol| (symbol.start_line, symbol.end_line))
}

pub(super) struct Report {
    pub(super) output: ToolOutput,
    definition: Option<Definition>,
}

impl Report {
    pub(super) fn plain(text: String) -> Self {
        Self {
            output: ToolOutput::ok(text),
            definition: None,
        }
    }

    // A cancelled worker can finish rendering after its caller has gone away.
    // Only the caller that returns the final page commits reading evidence.
    pub(super) fn into_output(self, session: &str) -> ToolOutput {
        if let Some(definition) = self.definition {
            definition.record_delivery(session, &self.output.text);
        }
        self.output
    }
}

impl Definition {
    fn record_delivery(&self, session: &str, output: &str) {
        let mut rows = output.lines();
        if !rows.any(|row| row == self.header) {
            return;
        }
        let source = self
            .source
            .lines()
            .skip(self.start - 1)
            .take(self.end - self.start + 1);
        let delivered = rows
            .zip(source)
            .take_while(|(sent, line)| sent == line)
            .count();
        if delivered > 0 {
            agyrs_outline::coverage::record(
                session,
                &self.path,
                &self.source,
                self.start,
                self.start + delivered - 1,
                agyrs_outline::coverage::Origin::Inspect,
            );
        }
    }
}

impl Context {
    fn locations(&self, sites: &[InspectionSite], coverage: &mut Coverage) -> String {
        let mut result: Vec<_> = sites
            .iter()
            .take(self.limit)
            .map(|site| {
                if self.root(&site.path).is_err() {
                    return "[external]".to_string();
                }
                format!("{}:{}", display_rel_path(&self.cwd, &site.path), site.line)
            })
            .collect();
        if sites.len() > self.limit {
            coverage.omit("max_results");
            result.push(format!("[partial] +{} more", sites.len() - self.limit));
        }
        result.join(", ")
    }

    fn definition(
        &self,
        target: &Target,
        sites: &[InspectionSite],
        coverage: &mut Coverage,
    ) -> Result<Definition, String> {
        let local_line = target.pos.0 as usize + 1;
        let language = detect_file_lang(&target.path);
        let name_matches = |sym: &OutlineSymbol| {
            symbol_name_eq(language, short_name(&sym.name), short_name(&target.symbol))
        };
        let (path, line, mode, missing_grammars) = match sites {
            [] => {
                let symbols = self
                    .analyzer
                    .extract_symbols_from_str(&target.path, &target.source);
                if enclosing(&symbols, local_line, &|sym| {
                    local_line == sym.decl_line_or_start() && name_matches(sym)
                })
                .is_some()
                {
                    (target.path.clone(), local_line, "static", Vec::new())
                } else {
                    let (path, line, missing) =
                        self.unique_definition(&target.symbol, Some(target))?;
                    (path, line, "static", missing)
                }
            }
            [only] => {
                if self.root(&only.path).is_err() {
                    return Err("[semantic] Definition: [external]".into());
                }
                (
                    canonicalize_best_effort(&only.path),
                    only.line,
                    "semantic",
                    Vec::new(),
                )
            }
            _ => {
                return Err(format!(
                    "[semantic] Ambiguous definitions: {}",
                    self.locations(sites, coverage)
                ));
            }
        };
        self.root(&path)?;
        let source = read_text_for_lsp(&path)
            .map_err(|_| "[partial] Cannot read current definition; retry.".to_string())?;
        let symbols = self.analyzer.extract_symbols_from_str(&path, &source);
        let declaration =
            |sym: &OutlineSymbol| line == sym.decl_line_or_start() || line == sym.start_line;
        let sym = enclosing(&symbols, line, &|sym| declaration(sym) && name_matches(sym))
            .or_else(|| enclosing(&symbols, line, &declaration));
        if path != target.path {
            let name = short_name(&target.symbol);
            let declaration_matches = sym.is_some_and(name_matches);
            let position_matches = sites
                .first()
                .is_none_or(|site| matches_site(site, &source, name));
            if !declaration_matches || !position_matches {
                return Err(format!(
                    "[partial] Cannot verify definition at {}:{line}; retry with the current declaration.",
                    display_rel_path(&self.cwd, &path)
                ));
            }
        }
        let (start, end, decl) = sym.map_or((line, line, line), |sym| {
            (sym.start_line, sym.end_line, sym.decl_line_or_start())
        });
        let body = source
            .lines()
            .skip(start.saturating_sub(1))
            .take(end - start + 1)
            .collect::<Vec<_>>()
            .join("\n");
        if body.is_empty() {
            return Err("[partial] Definition outside current source; retry.".into());
        }
        let revision = content_rev(&normalize_crlf_cow(&source));
        let rel = display_rel_path(&self.cwd, &path);
        let scope = if sym.is_none() {
            " [partial] line only"
        } else {
            ""
        };
        let header = format!("[{mode}] Definition {rel}:{start}-{end} [rev:{revision}]{scope}");
        Ok(Definition {
            free: path.extension().is_some_and(|ext| ext == "rs")
                && symbols
                    .iter()
                    .any(|item| item.kind == "fn" && item.decl_line_or_start() == decl),
            path,
            line: decl,
            start,
            end,
            revision,
            header: header.clone(),
            source,
            section: format!("{header}\n{body}"),
            missing_grammars,
        })
    }

    // Cheap lexical ranking only. The canonical root check still precedes every read.
    fn sample_path(&self, path: &Path) -> bool {
        let relative = self
            .roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())
            .unwrap_or(path);
        inspection::is_non_prod_caller_path(relative)
    }

    fn callers(
        &self,
        target: &Target,
        definition: Option<&Definition>,
        references: Option<&[InspectionSite]>,
        coverage: &mut Coverage,
    ) -> Result<String, String> {
        let max_sites = self.limit.saturating_mul(10).min(500);
        enum Evidence<'a> {
            Semantic(&'a InspectionSite),
            Static(SiteKind, String),
        }
        let mut by_file = BTreeMap::<(bool, PathBuf), Vec<(usize, Evidence<'_>)>>::new();
        let mut scan_incomplete;
        let label = if let Some(sites) = references {
            scan_incomplete = sites.len() > max_sites;
            "[semantic] refs + [static] grouping"
        } else {
            let Some(def) = definition else {
                coverage.scan_gap("callers_unavailable");
                return Ok("[partial] Callers: unavailable".to_string());
            };
            let root = self.root(&def.path)?;
            let rel = display_rel_path(root, &def.path);
            let shared = self.index.as_ref().and_then(|index| {
                let query = Lookup::Uses {
                    symbol: target.symbol.clone(),
                    file: def.path.clone(),
                    line: def.line,
                    free: def.free,
                    limit: max_sites,
                };
                index.lookup::<(Vec<Usage>, bool)>(root, query, self.deadline)
            });
            let (sites, truncated) = if let Some((hits, truncated)) = shared {
                let sites = hits
                    .into_iter()
                    .filter(|s| self.root(&s.path).is_ok())
                    .map(|s| inspection::UsageSite {
                        path: s.path,
                        line: s.line,
                        kind: s.kind,
                        snippet: s.snippet,
                    })
                    .collect();
                (sites, truncated)
            } else {
                inspection::classified_uses(
                    root,
                    &target.symbol,
                    (&rel, def.line, def.free),
                    self.analyzer.as_ref(),
                    self.config.workspace_engine,
                    self.deadline,
                    max_sites,
                )?
            };
            scan_incomplete = truncated;
            for site in sites {
                by_file
                    .entry((self.sample_path(&site.path), site.path))
                    .or_default()
                    .push((site.line, Evidence::Static(site.kind, site.snippet)));
            }
            "[static]"
        };

        let mut callers =
            BTreeMap::<(bool, SiteKind, String, usize, String), BTreeSet<usize>>::new();
        let mut remaining = max_sites;
        // LSP sites are sorted by path. Borrow one group at a time, visiting
        // sample paths last. Only classified sites consume the production cap.
        let semantic_files = [false, true].into_iter().flat_map(|sample| {
            references
                .unwrap_or_default()
                .chunk_by(|a, b| a.path == b.path)
                .map(move |group| (sample, group[0].path.as_path(), group, Vec::new()))
        });
        let static_files = by_file
            .iter_mut()
            .map(|((sample, path), hits)| (*sample, path.as_path(), &[][..], std::mem::take(hits)));
        let mut deferred = Vec::new();
        for (sample, path, group, hits) in semantic_files.chain(static_files) {
            if remaining == 0 || (sample && deferred.len() >= remaining) {
                break;
            }
            self.check()?;
            if !group.is_empty() && self.sample_path(path) != sample {
                continue;
            }
            if self.root(path).is_err() {
                scan_incomplete = true;
                continue;
            }
            let Ok(source) = read_text_for_lsp(path) else {
                scan_incomplete = true;
                continue;
            };
            let symbols = self.analyzer.extract_symbols_from_str(path, &source);
            let masked = std::cell::LazyCell::new(|| masked_source(path, &source));
            let lines: Vec<_> = source.lines().collect();
            let rel = display_rel_path(&self.cwd, path);
            let inline_tests = if !sample && detect_file_lang(path) == Some(FileLang::Rust) {
                inspection::collect_rust_inline_test_ranges(&symbols, &lines)
            } else {
                Vec::new()
            };
            let semantic = group
                .iter()
                .map(|site| (site.line, Evidence::Semantic(site)));
            for (index, (line, site)) in semantic.chain(hits).enumerate() {
                if index.is_multiple_of(256) {
                    self.check()?;
                }
                // The Rust walker emits disjoint ranges in source order.
                let next = inline_tests.partition_point(|&(_, end)| end < line);
                let inline = inline_tests
                    .get(next)
                    .is_some_and(|&(start, _)| start <= line);
                if inline && deferred.len() >= remaining {
                    continue;
                }
                let Some(code) = masked.get(line.saturating_sub(1)) else {
                    scan_incomplete = true;
                    continue;
                };
                let kind = match site {
                    Evidence::Semantic(loc) => {
                        if call_tokens(code)
                            .any(|(offset, _)| loc.byte_column0(lines[line - 1]) == offset)
                        {
                            SiteKind::Direct
                        } else if definition.is_some_and(|def| def.path == path && def.line == line)
                        {
                            continue;
                        } else if code.contains("=>") {
                            SiteKind::Registration
                        } else {
                            SiteKind::Reference
                        }
                    }
                    Evidence::Static(kind, snippet) => {
                        if !lines[line - 1].trim().starts_with(&snippet) {
                            scan_incomplete = true;
                            continue;
                        }
                        kind
                    }
                };
                let (start, name) = enclosing(&symbols, line, &function_like)
                    .map_or((line, "<module>"), |sym| {
                        (sym.decl_line_or_start(), sym.name.as_str())
                    });
                let key = (sample || inline, kind, rel.clone(), start, name.to_string());
                if inline {
                    deferred.push((key, line));
                } else {
                    callers.entry(key).or_default().insert(line);
                    remaining -= 1;
                    if remaining == 0 || (sample && deferred.len() >= remaining) {
                        break;
                    }
                }
            }
        }
        for (key, line) in deferred.into_iter().take(remaining) {
            callers.entry(key).or_default().insert(line);
        }
        let limited = callers.len() > self.limit;
        if scan_incomplete {
            coverage.scan_gap("caller_scan_incomplete");
        }
        if limited {
            coverage.omit("max_results");
        }
        let direct = callers
            .keys()
            .filter(|(_, kind, ..)| *kind == SiteKind::Direct)
            .count();
        let mut section = format!("{label} Callers (direct calls): {direct}");
        for ((_, kind, path, line, name), lines) in callers.into_iter().take(self.limit) {
            let locations = lines
                .into_iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join(",");
            if kind == SiteKind::Direct {
                section.push_str(&format!("\n  {path}:{line} {name} (L{locations})"));
            } else {
                section.push_str(&format!(
                    "\n  [{}] {path}:{line} {name} (L{locations})",
                    kind.label()
                ));
            }
        }
        if scan_incomplete || limited {
            section.push_str("\n[partial] Caller scan or results limited.");
        }
        Ok(section)
    }

    fn tests(
        &self,
        definition: Option<&Definition>,
        coverage: &mut Coverage,
    ) -> Result<String, String> {
        let Some(def) = definition else {
            coverage.scan_gap("tests_unavailable");
            return Ok("[partial] Tier-1 tests: unavailable".to_string());
        };
        self.check()?;
        let root = self.root(&def.path)?;
        let shared = self.index.as_ref().and_then(|index| {
            index.lookup::<Vec<String>>(
                root,
                Lookup::Tests {
                    file: def.path.clone(),
                },
                self.deadline,
            )
        });
        let checks = shared.unwrap_or_else(|| {
            inspection::tier_one_checks(
                root,
                display_rel_path(root, &def.path),
                self.analyzer.as_ref(),
                self.config.workspace_engine,
                self.deadline,
            )
        });
        let mut section = "[static] Tier-1 tests".to_string();
        if root != self.cwd {
            section.push_str(&format!(" (cwd {})", root.display()));
        }
        if checks.is_empty() {
            section.push_str(": none found within scan limits");
        }
        for command in checks.iter().take(self.limit) {
            section.push_str(&format!("\n  {command}"));
        }
        if checks
            .iter()
            .take(self.limit)
            .any(|command| command.contains("cargo test -p "))
        {
            section.push_str("\n  (Cargo success with 0 tests confirms compilation only)");
        }
        let scan_incomplete = Instant::now() >= self.deadline;
        let limited = checks.len() > self.limit;
        if scan_incomplete {
            coverage.scan_gap("test_discovery_limit");
        }
        if limited {
            coverage.omit("max_results");
        }
        if scan_incomplete || limited {
            section.push_str("\n[partial] Test scan or results limited.");
        }
        Ok(section)
    }

    pub(super) fn render_report(
        &self,
        target: Target,
        result: Option<Result<LspInspection, LspError>>,
    ) -> Result<Report, String> {
        let mut coverage = Coverage::default();
        let mut definitions = Vec::new();
        let mut references = None;
        let mut hover = "[partial] Hover: unavailable".to_string();
        let mut implementations = "[partial] Implementations: unavailable".to_string();
        let mut hints = "[partial] Type hints: unavailable".to_string();
        let status = match result {
            Some(Ok(info)) => {
                definitions = info.definitions.ok().flatten().unwrap_or_default();
                references = info.references.ok().flatten();
                let mut semantic = !definitions.is_empty()
                    || references.as_ref().is_some_and(|refs| !refs.is_empty());
                if let Ok(Some(text)) = info.hover {
                    hover = format!("[semantic] Hover: {text}");
                    semantic = true;
                }
                if let Ok(Some(items)) = info.type_hints {
                    let rel = display_rel_path(&self.cwd, &target.path);
                    let rev = content_rev(&normalize_crlf_cow(&target.source));
                    hints = format!(
                        "[semantic] Type hints {rel} [rev:{rev}] (line:UTF-16 column0): {}",
                        items.len()
                    );
                    for item in items.iter().take(self.limit) {
                        hints.push_str(&format!(
                            "\n  {}:{} {}",
                            item.line, item.character, item.label
                        ));
                    }
                    if items.len() > self.limit {
                        coverage.omit("max_results");
                        hints.push_str("\n[partial] Type hints limited.");
                    }
                    semantic |= !items.is_empty();
                }
                if let Ok(Some(sites)) = info.implementations {
                    implementations = if sites.is_empty() {
                        "[semantic] Implementations: 0".to_string()
                    } else {
                        format!(
                            "[semantic] Implementations: {}",
                            self.locations(&sites, &mut coverage)
                        )
                    };
                    semantic |= !sites.is_empty();
                }
                if semantic {
                    format!("[semantic] {} ({})", target.symbol, info.server)
                } else if target.mode == Mode::Required {
                    return Err("LSP required: no semantic evidence for this target".to_owned());
                } else {
                    format!("[static] {} [fallback: no semantic data]", target.symbol)
                }
            }
            Some(Err(err)) if target.mode == Mode::Required => {
                return Err(format!("LSP required: {err}"));
            }
            Some(Err(err)) => format!("[static] {} [fallback: {err}]", target.symbol),
            None => format!("[static] {}", target.symbol),
        };
        let definition = self.definition(&target, &definitions, &mut coverage);
        let def = definition.as_ref().ok();
        let callers = self
            .callers(&target, def, references.as_deref(), &mut coverage)
            .unwrap_or_else(|err| {
                coverage.scan_gap("callers_unavailable");
                format!("[partial] Callers unavailable: {err}")
            });
        let tests = self.tests(def, &mut coverage)?;
        if read_text_for_lsp(&target.path)? != target.source {
            return Err("[partial] Target changed during inspection; retry.".into());
        }
        if let Some(def) = def
            && def.path != target.path
            && (self.root(&def.path).is_err()
                || !read_text_for_lsp(&def.path)
                    .is_ok_and(|source| content_rev(&normalize_crlf_cow(&source)) == def.revision))
        {
            return Err("[partial] Definition changed during inspection; retry.".into());
        }
        let mut missing_grammars: BTreeSet<String> =
            target.missing_grammars.iter().cloned().collect();
        if let Some(def) = def {
            missing_grammars.extend(def.missing_grammars.iter().cloned());
        }
        let missing_grammars: Vec<String> = missing_grammars.into_iter().collect();
        let (body, definition) = match definition {
            Ok(mut def) => (std::mem::take(&mut def.section), Some(def)),
            Err(reason) => (reason, None),
        };
        let mut sections = vec![status];
        if !missing_grammars.is_empty() {
            coverage.scan_gap("missing_grammar");
            sections.push(format!(
                "[partial] {}",
                super::format_missing_grammars(&missing_grammars)
            ));
        }
        sections.push(body);
        if target.mode != Mode::Static {
            sections.extend([hover, implementations]);
        }
        if target.hint_lines.is_some() {
            sections.push(hints);
        }
        sections.extend([callers, tests]);
        let mut report = ToolOutput::ok(sections.join("\n"));
        report.structured_content = Some(coverage.metadata());
        // Keep the full report for the spill cursor. Only fit individual sections
        // when a continuation cannot be produced.
        let output = spill::report_output(
            "inspect",
            &self.cwd,
            self.config,
            self.chars,
            report,
            |text, chars, bytes| {
                if chars < 320 || bytes < 320 {
                    return enforce_char_and_byte_budget(text, chars, bytes);
                }
                sections[0].insert_str(0, "[partial] ");
                fit_sections(&sections, chars, bytes, "\n")
            },
        );
        Ok(Report { output, definition })
    }
}

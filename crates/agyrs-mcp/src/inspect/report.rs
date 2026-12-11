use super::{Context, Target, display_rel_path, inspection, read_text_for_lsp};
use crate::lsp_pos::{call_tokens, masked_source};
use agyrs_core::OutlineSymbol;
use agyrs_core::budget::{TruncateMode, fit_sections_to_byte_budget};
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::rev::content_rev;
use agyrs_lsp::{InspectionSite, LspError, LspInspection};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Instant;

struct Definition {
    path: PathBuf,
    line: usize,
    revision: String,
    section: String,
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

fn short_name(name: &str) -> &str {
    let name = name.rsplit([':', '.']).next().unwrap_or(name);
    name.split('<').next().unwrap_or(name)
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

impl Context {
    fn locations(&self, sites: &[InspectionSite]) -> String {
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
            result.push(format!("[partial] +{} more", sites.len() - self.limit));
        }
        result.join(", ")
    }

    fn definition(&self, target: &Target, sites: &[InspectionSite]) -> Result<Definition, String> {
        let local_line = target.pos.0 as usize + 1;
        let (path, line, mode) = match sites {
            [] => {
                let symbols = self
                    .analyzer
                    .extract_symbols_from_str(&target.path, &target.source);
                if enclosing(&symbols, local_line, &|sym| {
                    local_line == sym.decl_line_or_start()
                        && short_name(&sym.name) == short_name(&target.symbol)
                })
                .is_some()
                {
                    (target.path.clone(), local_line, "static")
                } else {
                    let (path, line) = self.unique_definition(&target.symbol)?;
                    (path, line, "static")
                }
            }
            [only] => {
                if self.root(&only.path).is_err() {
                    return Err("[semantic] Definition: [external]".into());
                }
                (canonicalize_best_effort(&only.path), only.line, "semantic")
            }
            _ => {
                return Err(format!(
                    "[semantic] Ambiguous definitions: {}",
                    self.locations(sites)
                ));
            }
        };
        self.root(&path)?;
        let source = read_text_for_lsp(&path)
            .map_err(|_| "[partial] Cannot read current definition; retry.".to_string())?;
        let symbols = self.analyzer.extract_symbols_from_str(&path, &source);
        let sym = enclosing(&symbols, line, &|sym| {
            line == sym.decl_line_or_start() || line == sym.start_line
        });
        if path != target.path {
            let name = short_name(&target.symbol);
            let declaration_matches = sym.is_some_and(|sym| short_name(&sym.name) == name);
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
        Ok(Definition {
            path,
            line: decl,
            section: format!(
                "[{mode}] Definition {rel}:{start}-{end} [rev:{revision}]{scope}\n{body}"
            ),
            revision,
        })
    }

    fn callers(
        &self,
        target: &Target,
        definition: Option<&Definition>,
        references: Option<Vec<InspectionSite>>,
    ) -> Result<String, String> {
        let max_sites = self.limit.saturating_mul(10).min(500);
        let mut by_file = BTreeMap::<PathBuf, Vec<(usize, Option<InspectionSite>)>>::new();
        let mut partial;
        let label = if let Some(sites) = references {
            partial = sites.len() > max_sites;
            for site in sites.into_iter().take(max_sites) {
                by_file
                    .entry(site.path.clone())
                    .or_default()
                    .push((site.line, Some(site)));
            }
            "[semantic] refs + [static] grouping"
        } else {
            let Some(def) = definition else {
                return Ok("[partial] Callers: unavailable".to_string());
            };
            let root = self.root(&def.path)?;
            let rel = display_rel_path(root, &def.path);
            let report = inspection::usage_lines(
                root,
                &target.symbol,
                (&rel, def.line),
                self.analyzer.as_ref(),
                self.config.workspace_engine,
                self.deadline,
                max_sites,
            )?;
            partial = report.truncated;
            for (path, line) in report.sites {
                by_file.entry(path).or_default().push((line, None));
            }
            "[static]"
        };

        let mut callers = BTreeMap::<(String, usize, String), BTreeSet<usize>>::new();
        for (path, hits) in by_file {
            self.check()?;
            if self.root(&path).is_err() {
                partial = true;
                continue;
            }
            let Ok(source) = read_text_for_lsp(&path) else {
                partial = true;
                continue;
            };
            let symbols = self.analyzer.extract_symbols_from_str(&path, &source);
            let masked = masked_source(&path, &source);
            let lines: Vec<_> = source.lines().collect();
            let rel = display_rel_path(&self.cwd, &path);
            for (line, site) in hits {
                let Some(code) = masked.get(line.saturating_sub(1)) else {
                    partial = true;
                    continue;
                };
                let is_call = call_tokens(code).any(|(offset, name)| match &site {
                    Some(loc) => loc.byte_column0(lines[line - 1]) == offset,
                    None => short_name(&target.symbol) == name,
                });
                if !is_call {
                    continue;
                }
                let (start, name) = enclosing(&symbols, line, &function_like)
                    .map_or((1, "<module>"), |sym| {
                        (sym.decl_line_or_start(), sym.name.as_str())
                    });
                callers
                    .entry((rel.clone(), start, name.to_string()))
                    .or_default()
                    .insert(line);
            }
        }
        partial |= callers.len() > self.limit;
        let mut section = format!("{label} Callers (direct calls): {}", callers.len());
        for ((path, line, name), lines) in callers.into_iter().take(self.limit) {
            let locations = lines
                .into_iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join(",");
            section.push_str(&format!("\n  {path}:{line} {name} (L{locations})"));
        }
        if partial {
            section.push_str("\n[partial] Caller scan or results limited.");
        }
        Ok(section)
    }

    fn tests(&self, definition: Option<&Definition>) -> Result<String, String> {
        let Some(def) = definition else {
            return Ok("[partial] Tier-1 tests: unavailable".to_string());
        };
        self.check()?;
        let root = self.root(&def.path)?;
        let checks = inspection::tier_one_checks(
            root,
            display_rel_path(root, &def.path),
            self.analyzer.as_ref(),
            self.config.workspace_engine,
            self.deadline,
        );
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
            section.push_str("\n  (0 tests total = compilation only)");
        }
        if checks.len() > self.limit || Instant::now() >= self.deadline {
            section.push_str("\n[partial] Test scan or results limited.");
        }
        Ok(section)
    }

    pub(super) fn report(
        &self,
        target: Target,
        result: Result<LspInspection, LspError>,
    ) -> Result<String, String> {
        let mut definitions = Vec::new();
        let mut references = None;
        let mut hover = "[partial] Hover: unavailable".to_string();
        let mut implementations = "[partial] Implementations: unavailable".to_string();
        let mut status = match result {
            Ok(info) => {
                definitions = info.definitions.ok().flatten().unwrap_or_default();
                references = info.references.ok().flatten();
                let mut semantic = !definitions.is_empty() || references.is_some();
                if let Ok(Some(text)) = info.hover {
                    hover = format!("[semantic] Hover: {text}");
                    semantic = true;
                }
                if let Ok(Some(sites)) = info.implementations {
                    implementations = if sites.is_empty() {
                        "[semantic] Implementations: 0".to_string()
                    } else {
                        format!("[semantic] Implementations: {}", self.locations(&sites))
                    };
                    semantic = true;
                }
                if semantic {
                    format!("[semantic] {} ({})", target.symbol, info.server)
                } else {
                    format!("[static] {} [fallback: no semantic data]", target.symbol)
                }
            }
            Err(err) => format!("[static] {} [fallback: {err}]", target.symbol),
        };
        let definition = self.definition(&target, &definitions);
        let def = definition.as_ref().ok();
        let callers = self
            .callers(&target, def, references)
            .unwrap_or_else(|err| format!("[partial] Callers unavailable: {err}"));
        let tests = self.tests(def)?;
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
        let body = definition.map_or_else(|reason| reason, |def| def.section);
        let mut sections = vec![body, hover, implementations, callers, tests];
        let bytes = self.config.inline_max_bytes;
        let size = sections.iter().map(String::len).sum::<usize>() + sections.len() + status.len();
        if size > bytes
            || sections
                .iter()
                .map(|part| part.chars().count())
                .sum::<usize>()
                + sections.len()
                + status.chars().count()
                > self.chars
        {
            status = format!("[partial] {status}");
        }
        if self.chars < 320 || bytes < 320 {
            return Ok(format!("{status}\n{}", sections.join("\n")));
        }
        sections.insert(0, status);
        Ok(fit_sections_to_byte_budget(
            &sections,
            self.chars,
            bytes,
            "\n",
            TruncateMode::Head,
        ))
    }
}

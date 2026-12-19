mod query;
mod retrieval;
mod scope;
#[cfg(test)]
pub(super) mod semantic_tests;

use super::{Context, WalkedFile};
use crate::diff_impact::callers::line_calls_symbol;
use crate::diff_impact::callers_filter::is_rust_inline_test_attr;
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::lang::is_test_path;
use query::ChangeVerb;
pub(super) use query::Query;
use regex::Regex;
use scope::{declaration_context, local_context};
use std::cmp::Reverse;
use std::path::Path;

const LOCAL_LINES: usize = 32;

// Share the same lexical test boundary with the comment/declaration collector.
#[derive(Default)]
struct InlineTests {
    active: bool,
    test_attr: bool,
}

impl InlineTests {
    fn observe(&mut self, raw: &str) -> bool {
        if raw.starts_with('}') {
            self.active = false;
        }
        if raw.starts_with("#[") {
            self.test_attr |= is_rust_inline_test_attr(raw);
        } else if !raw.starts_with(char::is_whitespace) && !raw.is_empty() && !raw.starts_with("//")
        {
            self.active = raw.starts_with("mod tests {") || self.test_attr;
            self.test_attr = false;
        }
        self.active
    }
}

struct MatchedLine<'a> {
    raw: &'a str,
    terms: u64,
}

struct RankedLine<'a> {
    score: usize,
    line: usize,
    source: &'a str,
    missing: u64,
    exact: bool,
    scope: u64,
}

impl RankedLine<'_> {
    fn priority(&self) -> (u32, bool, bool, Reverse<usize>) {
        (
            self.missing.count_ones(),
            retrieval::is_comment(self.source),
            !self.exact,
            Reverse(self.score),
        )
    }
}

fn term_indices(mut mask: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let index = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(index)
    })
}

impl Query {
    #[cfg(test)]
    fn best(&self, path: &str, text: &str) -> Vec<Hit> {
        let production = Group::for_path(path) == Group::Code;
        let lines: Vec<_> = text
            .lines()
            .map(|raw| MatchedLine {
                raw,
                terms: self.line_terms(raw.trim(), production),
            })
            .collect();
        self.rank_lines(path, text, self.name_terms(path), &lines)
    }

    fn rank_lines(
        &self,
        path: &str,
        text: &str,
        path_terms: u64,
        lines: &[MatchedLine<'_>],
    ) -> Vec<Hit> {
        let group = Group::for_path(path);
        let all_terms = u64::MAX >> (u64::BITS as usize - self.terms.len());
        let file_terms = lines.iter().fold(0, |mask, line| mask | line.terms);
        let file_name = Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let path_match = self.paths.iter().any(|needle| {
            path.to_ascii_lowercase()
                .strip_suffix(needle)
                .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
        }) || self
            .identifiers
            .as_ref()
            .is_some_and(|re| re.is_match(file_name));
        let has_identifier = self
            .identifiers
            .as_ref()
            .is_some_and(|re| re.is_match(text));
        if !path_match && !has_identifier && file_terms == 0 {
            return Vec::new();
        }
        let absent = all_terms & !(file_terms | path_terms);
        let descriptive =
            group == Group::Code && self.identifiers.is_some() && self.terms.len() >= 5;
        let named_file = descriptive && self.words.is_match(file_name);
        let body_limit = if descriptive {
            2 * LOCAL_LINES
        } else {
            LOCAL_LINES
        };
        let fallback = !path_match && !has_identifier && !named_file && absent.count_ones() > 1;
        if fallback && (group != Group::Code || !self.allows_phrase_fallback(absent)) {
            return Vec::new();
        }
        let mut best: [Option<RankedLine<'_>>; 2] = [None, None];
        let mut tests = InlineTests::default();
        let rust_source = group == Group::Code && path.ends_with(".rs");
        let entry = matches!(
            path.rsplit('/').next(),
            Some("mod.rs" | "lib.rs" | "__init__.py" | "index.ts" | "index.js")
        );
        for (index, &MatchedLine { raw, terms }) in lines.iter().enumerate() {
            let line = raw.trim();
            let test_module = rust_source && tests.observe(raw);
            if terms == 0 && !path_match {
                continue;
            }
            let name = declaration_name(line);
            if terms == 0 && name.is_none() && index != 0 {
                continue;
            }
            let identifier = self.identifiers.as_ref().and_then(|re| re.find(line));
            let matches_name = |pattern: &Option<Regex>| {
                name.is_some_and(|name| pattern.as_ref().is_some_and(|re| re.is_match(name)))
            };
            let declared = matches_name(&self.identifiers);
            // A test can name the option between underscores. Keep this evidence
            // on the declaration line so a requested value still has to match.
            let named_test =
                (group == Group::Test || test_module) && matches_name(&self.test_identifiers);
            let plural = self.multiple_files
                && name.is_some_and(|s| s.contains("paths") || s.contains("files"));
            let exact = path_match
                || named_test
                || plural
                || identifier.is_some()
                    && (declared || self.actions.is_empty() || self.actions.is_match(line));
            let mut scope = terms | path_terms;
            let coverage = scope.count_ones() as usize;
            let action = name.is_some_and(|name| self.actions.is_match(name));
            let matches_stem = named_file
                && !test_module
                && name.is_some_and(|name| {
                    retrieval::identifier_words(name)
                        .any(|word| word.eq_ignore_ascii_case(file_name))
                });
            let decl_terms = name.map_or(0, |name| self.decl_name_terms(name));
            let name_hints = if descriptive && !test_module && has_identifier {
                name.map_or(0, |name| self.name_terms(name))
            } else {
                0
            };
            let named_declaration = declared || matches_stem && has_identifier || plural && action;
            let condition =
                line.starts_with("if ") || line.starts_with("&& ") || line.starts_with("|| ");
            let mut score = coverage * 60
                + terms.count_ones() as usize * 20
                + path_terms.count_ones() as usize * 12;
            let mut gap = absent;
            let mut body_gap = all_terms;
            if !exact
                && !fallback
                && group == Group::Code
                && !test_module
                && name.is_some()
                && (matches_stem || name_hints.count_ones() >= 2 || action || coverage >= 2)
                && self.terms.len() > 2
                && scope != all_terms
            {
                let body = local_context(lines, index, true, body_limit);
                body_gap = self.missing_in_body(body, all_terms) & !decl_terms;
                gap = body_gap & !path_terms;
                scope = all_terms & !gap;
            } else if !exact && gap == 0 && scope != all_terms && group != Group::Rule {
                let nearby = if self.terms.len() <= 2 || group == Group::Doc {
                    &lines[index.saturating_sub(8)..lines.len().min(index + 16)]
                } else if name.is_some() || condition && coverage + 1 == self.terms.len() {
                    local_context(lines, index, name.is_some(), LOCAL_LINES)
                } else {
                    &[][..]
                };
                let matched_nearby = if group == Group::Code && !test_module {
                    self.missing_in_body(nearby, all_terms & !scope) == 0
                } else {
                    nearby.iter().fold(scope, |mask, line| mask | line.terms) == all_terms
                };
                if (action || coverage >= 2) && matched_nearby {
                    if self.terms.len() <= 2 {
                        score += 35;
                    }
                    if group == Group::Code && !test_module {
                        scope = all_terms;
                    }
                } else if group == Group::Code && !test_module && coverage + 1 == self.terms.len() {
                    gap = all_terms & !scope;
                } else {
                    continue;
                }
            }
            // Inflections can prompt a body scan. Only words confirmed in the
            // declaration or its own body count towards the two-keyword rule.
            let relevant = (name_hints & (decl_terms | !body_gap)).count_ones() >= 2;
            if fallback {
                if test_module
                    || line.starts_with(['/', '#'])
                    || line.starts_with("* ")
                    || (scope | absent) != all_terms
                {
                    continue;
                }
            } else if !exact
                && gap != 0
                && (scope.count_ones() as usize + 1 != self.terms.len()
                    || matches!(self.change_verb, ChangeVerb::One(verb) if gap != 1 << verb)
                    || coverage == 1 && decl_terms == 0)
            {
                // A long request can mention an option separately from the function
                // implementing it. Keep a declaration only when its name agrees with
                // the file stem or multiple keywords and the body supports three terms.
                if !descriptive || test_module || name.is_none() || (!matches_stem && !relevant) {
                    continue;
                }
                let body_supported = (all_terms & !body_gap).count_ones();
                if body_supported < 3 || gap.count_ones() < 2 {
                    continue;
                }
            }
            if named_declaration {
                score += 350;
            } else if matches_stem || relevant {
                if matches_stem {
                    score += 60;
                }
                if has_identifier {
                    score += 120;
                }
            }
            let missing = if exact {
                if path_match {
                    score += 430;
                }
                if identifier.is_some() || named_test {
                    score += 175;
                }
                let parameter_key = self.literal.contains("参数")
                    && identifier.is_some_and(|id| {
                        let after = line[id.end()..]
                            .trim_start_matches(['\'', '"'])
                            .trim_start();
                        let before = line[..id.start()].trim_end_matches(['\'', '"']);
                        after.starts_with(':') && !after.starts_with("::")
                            || before.ends_with(".get(")
                            || before.ends_with(".insert(")
                    });
                if parameter_key {
                    score += 325;
                    if line.starts_with('"') || line.contains(".get(") {
                        score += 140;
                    }
                }
                let mut missing = if named_declaration
                    || group == Group::Code && !test_module && name.is_some()
                {
                    let body = if named_declaration || matches_stem {
                        declaration_context(lines, index, body_limit)
                    } else {
                        local_context(lines, index, true, body_limit)
                    };
                    let after_decl =
                        self.missing_in_body(&lines[index..=index], all_terms) & !decl_terms;
                    self.missing_in_body(body, after_decl) & !path_terms
                } else {
                    all_terms & !scope
                };
                if parameter_key
                    && let Some(term) = self.labels.iter().position(|label| label == "参数")
                {
                    missing &= !(1 << term);
                }
                scope = all_terms & !missing;
                missing
            } else {
                gap
            };
            if line.to_lowercase().contains(&self.literal) {
                score += 25;
            }
            if self
                .optimization_hint
                .as_ref()
                .is_some_and(|re| re.is_match(line))
            {
                score += 25;
            }
            if let Some(name) = name {
                score += 20;
                if group == Group::Test || test_module {
                    score += 45;
                } else if group == Group::Code {
                    score += decl_terms.count_ones() as usize * 25;
                    if name.eq_ignore_ascii_case(&self.literal) {
                        score += 120;
                    }
                    if action {
                        score += 35;
                        if line.starts_with("pub ") || line.starts_with("export ") {
                            score += 65;
                            if entry {
                                score += 55;
                            }
                        }
                    }
                }
            }
            if line.starts_with("&& ") || line.starts_with("|| ") {
                score += 25;
            }
            if path.ends_with("CHANGELOG.md") {
                score = score.saturating_sub(20);
            }
            if line.contains("&&")
                || line.starts_with("if ")
                || line.contains("::") && line.contains('(')
            {
                score += 10;
            }
            if line.starts_with("//")
                || line.starts_with("use ")
                || line.starts_with("import ")
                || group == Group::Code && line.starts_with('"')
            {
                score = score.saturating_sub(45);
            }
            let candidate = RankedLine {
                score,
                line: index + 1,
                source: line,
                missing,
                exact,
                scope,
            };
            let slot = &mut best[usize::from(test_module)];
            if slot
                .as_ref()
                .is_none_or(|previous| candidate.priority() < previous.priority())
            {
                *slot = Some(candidate);
            }
        }
        best.into_iter()
            .zip([group, Group::Test])
            .filter_map(|(candidate, group)| {
                let candidate = candidate?;
                let comment = retrieval::is_comment(candidate.source);
                Some(Hit {
                    path: path.into(),
                    revision: String::new(),
                    line: candidate.line,
                    score: candidate.score,
                    group,
                    comment,
                    infer: !comment
                        && (candidate.missing == 0
                            || candidate.missing.count_ones() == 1
                                && candidate.scope.count_ones() >= 3),
                    missing: term_indices(candidate.missing)
                        .map(|index| self.labels[index].clone())
                        .collect(),
                    exact: candidate.exact,
                    fallback,
                    scope: candidate.scope,
                    association: String::new(),
                    excerpt: self
                        .excerpt(candidate.source)
                        .unwrap_or_else(|| slice_safe_chars(candidate.source, 200).to_owned()),
                })
            })
            .collect()
    }
}

fn declaration_name(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace();
    for word in words.by_ref() {
        match word {
            "pub" | "export" | "default" | "async" | "const" | "unsafe" => continue,
            "fn" | "function" | "def" | "func" => break,
            _ if word.starts_with("pub(") => continue,
            _ => return None,
        }
    }
    words.next()?.split(['(', '<', ':']).next()
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Group {
    Code,
    Rule,
    Test,
    Doc,
}

impl Group {
    fn for_path(path: &str) -> Self {
        let name = path.rsplit('/').next().unwrap_or(path);
        if name.eq_ignore_ascii_case("AGENTS.md") || name.eq_ignore_ascii_case("CONTRIBUTING.md") {
            Self::Rule
        } else if retrieval::is_document(path) {
            if path.starts_with("specs/") {
                Self::Rule
            } else {
                Self::Doc
            }
        } else if is_test_path(Path::new(path)) || path.starts_with("tests/") {
            Self::Test
        } else {
            Self::Code
        }
    }
}

pub(super) struct Hit {
    pub path: String,
    pub revision: String,
    pub line: usize,
    pub group: Group,
    score: usize,
    pub infer: bool,
    comment: bool,
    fallback: bool,
    missing: Vec<String>,
    exact: bool,
    scope: u64,
    excerpt: String,
    pub(super) association: String,
}

impl Hit {
    pub(super) fn deadline_clue(&self) -> Option<String> {
        // A graph-only candidate has no directly matched excerpt.
        if self.excerpt.is_empty() && !self.association.is_empty() {
            return None;
        }
        Some(format!(
            "{}:{}  {} [unverified: deadline]",
            self.path, self.line, self.excerpt
        ))
    }

    pub fn render(&self, owner: Option<(String, usize)>) -> String {
        let name = owner
            .map(|(name, line)| format!("{name} (L{line})  "))
            .unwrap_or_default();
        let confidence = if self.missing.is_empty() {
            String::new()
        } else {
            format!("[weak match; missing: {}] ", self.missing.join(", "))
        };
        format!(
            "{confidence}{}:{}  {name}{}{}",
            self.path, self.line, self.excerpt, self.association
        )
    }
}

pub(super) use retrieval::{BorrowedSources, cached_sources, is_document, retain_current_sources};

// Infer proximity from conventional Rust paths without probing manifests.
// Resolve src/ first so src/tests/ and src/render/ share the same package.
fn rust_package_dir(path: &str) -> Option<&str> {
    let path = path.strip_suffix(".rs")?;
    if let Some((dir, _)) = path.rsplit_once("/src/") {
        return Some(dir);
    }
    if path.starts_with("src/") || path.starts_with("tests/") {
        return Some("");
    }
    path.rsplit_once("/tests/").map(|(dir, _)| dir)
}

pub(super) fn search(
    context: &mut Context<'_>,
    files: &[WalkedFile],
    query: &Query,
) -> (Vec<Hit>, Vec<String>) {
    let (mut hits, clues) = retrieval::search(context, files, query);
    if hits
        .iter()
        .any(|hit| hit.group == Group::Code && !hit.fallback)
    {
        hits.retain(|hit| !hit.fallback);
    }
    if hits.iter().any(|hit| hit.missing.is_empty()) {
        let strong_code = hits
            .iter()
            .any(|hit| hit.group == Group::Code && hit.missing.is_empty());
        hits.retain(|hit| {
            hit.missing.is_empty() || hit.group == Group::Code && (hit.exact || !strong_code)
        });
    }
    let rank = |hit: &Hit| {
        (
            hit.missing.len(),
            hit.group == Group::Code && hit.comment,
            Reverse(hit.score),
        )
    };
    if query.identifiers.is_some()
        && let Some(package) = hits
            .iter()
            .filter(|hit| hit.group == Group::Code)
            .min_by_key(|hit| rank(hit))
            .and_then(|hit| rust_package_dir(&hit.path))
            .map(str::to_owned)
    {
        // Outweigh a verbatim query in a fixture (25), but keep stronger remote tests.
        for hit in &mut hits {
            if hit.group == Group::Test && rust_package_dir(&hit.path) == Some(&package) {
                hit.score += 30;
            }
        }
    }
    hits.sort_by_key(rank);
    if !query.actions.is_empty()
        && let Some(primary) = hits.iter().find(|hit| hit.group == Group::Code)
    {
        let path = primary.path.clone();
        let parent = Path::new(&path).parent();
        let identifier = primary
            .excerpt
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .filter(|word| !word.is_empty())
            .max_by_key(|word| query.terms.matches(word).iter().count())
            .filter(|word| query.terms.matches(word).iter().count() >= 2)
            .map(str::to_owned);
        let related: Vec<_> = hits
            .iter()
            .filter(|hit| hit.group == Group::Code && Path::new(&hit.path).parent() == parent)
            .filter_map(|hit| declaration_name(&hit.excerpt))
            .filter(|name| !name.is_empty() && query.actions.is_match(name))
            .take(3)
            .map(str::to_owned)
            .collect();
        hits.sort_by_key(|hit| {
            let affinity = if hit.group == Group::Test
                && identifier.as_deref().is_some_and(|word| {
                    declaration_name(&hit.excerpt).is_some_and(|name| name.contains(word))
                }) {
                130
            } else if hit.group == Group::Test && hit.path == path {
                90
            } else if hit.group == Group::Code && hit.path == path {
                130
            } else if Path::new(&hit.path).parent() == parent
                && hit.group == Group::Code
                && query.actions.is_match(&hit.excerpt)
            {
                if declaration_name(&hit.excerpt).is_none()
                    && related
                        .iter()
                        .any(|name| line_calls_symbol(&hit.excerpt, name))
                {
                    130
                } else {
                    85
                }
            } else if hit.group == Group::Test && Path::new(&hit.path).parent() == parent {
                40
            } else {
                0
            };
            (
                hit.missing.len(),
                hit.group == Group::Code && hit.comment,
                Reverse(hit.score + affinity),
            )
        });
    }
    (hits, clues)
}

#[cfg(test)]
mod dictionary_contract_tests {
    use super::query::{ACTIONS, ALIASES};
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashSet;

    proptest! {
        #[test]
        fn code_evidence_requires_whole_words_on_one_or_multiple_lines(suffix in "[a-z]{2,10}") {
            let query = Query::parse("remaining budget check").unwrap();
            for separator in [" ", "\n        "] {
                let source = format!("if remaining_budget() &&{separator}check_sub() {{}}");
                for name in ["check_sub", "checkSyntax", "checks"] {
                    let hits = query.best("ops.rs", &source.replace("check_sub", name));
                    prop_assert_eq!(hits.len(), 1);
                    prop_assert!(hits[0].missing.is_empty() && hits[0].infer, "{}", hits[0].render(None));
                }
                for name in ["checked_sub", &format!("check{suffix}_sub")] {
                    let hits = query.best("ops.rs", &source.replace("check_sub", name));
                    prop_assert_eq!(hits.len(), 1);
                    prop_assert_eq!(hits[0].missing.as_slice(), ["check"], "{}", hits[0].render(None));
                    prop_assert_eq!(hits[0].scope.count_ones(), 2);
                    prop_assert!(!hits[0].infer);
                }
            }
        }
    }

    #[test]
    fn code_evidence_checks_declarations_parameters_and_exact_identifier_uses() {
        let query = Query::parse("check line definition").unwrap();
        let source = "fn build_checkpoint_definition(inline_max_bytes: usize) {}";
        let hits = query.best("ops.rs", source);
        assert!(hits.is_empty(), "{}", hits[0].render(None));
        let valid = "fn build_checker_definition(line: usize) {}";
        assert!(query.best("ops.rs", valid)[0].missing.is_empty());

        let query = Query::parse("remaining_budget check").unwrap();
        let hits = query.best("ops.rs", "let _ = remaining_budget.checked_sub(1);");
        assert_eq!(hits[0].missing, ["check"]);
        assert!(!hits[0].infer);
    }

    #[test]
    fn exact_identifiers_supply_only_their_own_words() {
        for (raw, source, missing) in [
            ("checked_sub check", "value.checked_sub(1);", "check"),
            (
                "remaining CHECKED check",
                "let remaining = value.checked_sub(1);",
                "check",
            ),
            (
                "remaining CHECKED check",
                "fn remaining_checked() {}",
                "check",
            ),
            ("PowerShell pow", "fn powershell() {}", "pow"),
        ] {
            let hits = Query::parse(raw).unwrap().best("ops.rs", source);
            assert_eq!(hits.len(), 1, "{raw}: {source}");
            assert_eq!(hits[0].missing, [missing], "{raw}: {source}");
            assert!(!hits[0].infer, "{raw}: {source}");
        }
    }

    #[test]
    fn descriptive_name_hints_need_independent_body_evidence() {
        let query = Query::parse("range anchor end_target duplicate selection").unwrap();
        let source = "fn anchored_range() {\n    let end_target = get_anchor();\n}\n";
        for path in ["anchored.rs", "ops.rs"] {
            let hits = query.best(path, source);
            assert_eq!(hits[0].line, 1, "{}", hits[0].render(None));
            assert_eq!(hits[0].missing, ["duplicate", "selection"]);
            assert!(!hits[0].infer);

            let hits = query.best(path, &source.replace("get_anchor", "get_value"));
            assert_eq!(hits[0].line, 2, "{}", hits[0].render(None));
        }
    }

    #[test]
    fn declaration_uses_whole_body_words_and_keeps_unmatched_terms_visible() {
        let source = concat!(
            "/// PowerShell handles -cin and -cnotin\n",
            "fn normalize_powershell_ops() {\n",
            "    let operators = [\"-cin\", \"-cnotin\"];\n",
            "    let prev = i.checked_sub(1);\n",
            "    // check\n",
            "}\n",
            "fn check_syntax() {}\n",
        );
        for (suffix, missing) in [
            ("语法检查", "语法检查"),
            ("syntax check", "check"),
            ("syntax", ""),
            ("checking", "checking"),
        ] {
            let query = Query::parse(&format!("PowerShell -cin -cnotin {suffix}")).unwrap();
            for replacement in ["checked_sub", "safe_sub"] {
                let text = source.replace("checked_sub", replacement);
                let hits = query.best("syntax.rs", &text);
                assert_eq!(hits[0].line, 2, "{suffix} {replacement}");
                assert_eq!(
                    hits[0].missing.join(", "),
                    missing,
                    "{suffix} {replacement}"
                );
            }
        }
        let query = Query::parse("PowerShell -cin -cnotin syntax check").unwrap();
        let hits = query.best("syntax.rs", &source.replace("checked_sub", "checkSyntax"));
        assert_eq!(hits[0].line, 2);
        assert!(hits[0].missing.is_empty());
    }

    #[test]
    fn exact_declaration_updates_scope_and_condition_or_two_term_lines_require_whole_words() {
        let exact_src = concat!(
            "fn normalize_powershell_ops() {\n",
            "    let operators = [\"-cin\", \"-cnotin\"];\n",
            "    let prev = i.checked_sub(1);\n",
            "}\n",
        );
        let exact_query = Query::parse("normalize_powershell_ops -cin -cnotin check").unwrap();
        let exact_hits = exact_query.best("syntax.rs", exact_src);
        assert_eq!(exact_hits[0].line, 1);
        assert_eq!(exact_hits[0].missing, ["check"]);
        assert!(
            exact_hits[0].scope.count_ones() >= 5 && exact_hits[0].infer,
            "scope={:#b} infer={}",
            exact_hits[0].scope,
            exact_hits[0].infer
        );

        let cond_src = concat!(
            "pub fn normalize_powershell_cin_cnotin() {\n",
            "    let prev = i.checked_sub(1);\n",
            "    if power_shell(\"-cin\", \"-cnotin\") && prev.is_some() {}\n",
            "}\n",
        );
        let cond_query = Query::parse("PowerShell -cin -cnotin check").unwrap();
        let cond_hits = cond_query.best("syntax.rs", cond_src);
        assert_eq!(
            cond_hits[0].line, 1,
            "condition line must not claim a false zero-missing match via nearby checked_sub"
        );
        assert_eq!(cond_hits[0].missing, ["check"]);

        let two_term_src = "fn rename_symbol() {\n    let prev = i.checked_sub(1);\n}\n";
        let two_term_query = Query::parse("rename check").unwrap();
        let two_term_hits = two_term_query.best("edit.rs", two_term_src);
        assert_eq!(two_term_hits[0].line, 1);
        assert_eq!(two_term_hits[0].missing, ["check"]);
    }

    #[test]
    fn declared_compound_aliases_can_still_supply_a_missing_action() {
        for (keyword, expression) in [
            ("预演", "dry_run"),
            ("热重载", "hot_reload"),
            ("脱敏", "mask_secret"),
        ] {
            let query = Query::parse(&format!("dispatch_job {keyword}")).unwrap();
            let source = format!("fn dispatch_job() {{\n    if {expression} {{ return; }}\n}}");
            let hits = query.best("handler.rs", &source);
            assert_eq!(hits[0].line, 1);
            assert!(
                hits[0].missing.is_empty(),
                "{keyword}: {:?}",
                hits[0].missing
            );
        }
    }

    #[test]
    fn task_context_covers_engineering_phrases_without_async_await_or_change_noise() {
        for (phrase, symbol) in [
            ("安装", "install_plugin"),
            ("装配", "setup"),
            ("工作流", "verifyWorkflow"),
            ("排名", "symbol_rank"),
            ("排序", "sort_results"),
            ("同步", "sync_plugin"),
            ("更新", "update_config"),
            ("截断", "truncated"),
            ("续读", "resume_cursor"),
            ("预演", "dry_run"),
            ("预演", "preview"),
            ("事务", "run_transaction"),
            ("卡住", "hang"),
            ("阻塞", "readBlock"),
            ("卡住", "wait_for_job"),
            ("编码", "charset"),
            ("乱码", "decode_bytes"),
            ("宿主", "host_profile"),
            ("宿主", "profile"),
            ("误报", "false_positive"),
            ("漏报", "missing"),
            ("漏报", "result_filter"),
        ] {
            let query = Query::parse(phrase).unwrap();
            assert_eq!(query.terms.len(), 1, "{phrase}");
            assert!(query.terms.is_match(symbol), "{phrase}: {symbol}");
        }
        for phrase in ["同步", "卡住", "阻塞", "宿主"] {
            let query = Query::parse(phrase).unwrap();
            assert!(
                !query
                    .terms
                    .is_match("async fn change_ghost() { future.await; }"),
                "{phrase}"
            );
        }
    }

    #[test]
    fn dictionary_entries_are_unique_nonempty_and_compile_for_both_zh_and_en() {
        let mut seen_phrases = HashSet::new();
        for (table, entries) in [("ACTIONS", ACTIONS), ("ALIASES", ALIASES)] {
            for &(phrase, aliases) in entries {
                assert!(
                    !phrase.trim().is_empty(),
                    "{table} contains an empty Chinese phrase"
                );
                assert!(
                    seen_phrases.insert(phrase),
                    "duplicate Chinese dictionary key across ACTIONS/ALIASES: {phrase}"
                );
                let parts: Vec<&str> = aliases.split('|').collect();
                assert!(
                    !parts.is_empty() && parts.iter().all(|part| !part.trim().is_empty()),
                    "{table} entry `{phrase}` has empty alias segment in `{aliases}`"
                );
                let parsed_zh = Query::parse(phrase)
                    .unwrap_or_else(|e| panic!("{table} phrase `{phrase}` failed to parse: {e}"));
                assert!(
                    !parsed_zh.terms.is_empty(),
                    "{table} phrase `{phrase}` produced empty term matcher"
                );
                if table == "ACTIONS" {
                    assert!(
                        !parsed_zh.actions.is_empty(),
                        "ACTIONS phrase `{phrase}` must populate query.actions"
                    );
                }
            }
        }
    }

    #[test]
    fn optimization_terms_recognize_code_vocabulary_without_matching_clock_or_block() {
        for (query, identifier) in [
            ("复用", "reused"),
            ("重用", "reusing"),
            ("优化", "performance"),
            ("加速", "fastPath"),
            ("性能", "performance"),
            ("优化性能", "fast_path"),
            ("性能优化", "optimize_scan"),
            ("optimize", "fastPath"),
            ("performance", "optimize_scan"),
            ("并发", "parallel"),
            ("锁竞争", "lock_contention"),
            ("增量", "incremental"),
            ("截断", "truncated"),
            ("降级", "fallback"),
            ("回退", "fallback"),
            ("合并", "coalesce"),
            ("释放", "evict"),
            ("回收", "reclaim"),
        ] {
            let parsed = Query::parse(query).unwrap();
            assert!(parsed.terms.is_match(identifier), "{query}: {identifier}");
        }
        for query in ["锁竞争", "lock", "锁竞争 lock"] {
            let locks = Query::parse(query).unwrap();
            assert_eq!(locks.terms.len(), 1, "{query}");
            assert!(locks.terms.is_match("readLock"), "{query}");
            assert!(locks.terms.is_match("file_locks"), "{query}");
            assert!(!locks.terms.is_match("clock_block"), "{query}");
            assert!(
                !locks.terms.is_match("open_regular_file_nonblocking"),
                "{query}"
            );
            assert!(
                !locks.terms.is_match("format_file_block_override"),
                "{query}"
            );
        }
        assert_eq!(Query::parse("evict").unwrap().terms.len(), 1);
        let evict_release = Query::parse("evict 释放 缓存").unwrap();
        assert_eq!(evict_release.terms.len(), 2);
        assert_eq!(evict_release.actions.len(), 1);
        assert_eq!(
            evict_release.terms.matches("release_cache").iter().count(),
            2
        );
        let evict_clear = Query::parse("evict 清理 缓存").unwrap();
        assert_eq!(evict_clear.terms.len(), 2);
        assert_eq!(evict_clear.actions.len(), 1);
        assert_eq!(evict_clear.terms.matches("clear_cache").iter().count(), 2);
    }

    #[test]
    fn all_64_terms_can_span_a_body_and_exact_matches_skip_comments() {
        let terms: Vec<_> = (0..64).map(|i| format!("key{i:02}")).collect();
        let source = format!(
            "fn key00_key01() {{\n    {}\n    {}\n}}",
            terms[2..32].join(" "),
            terms[32..].join(" ")
        );
        let query = terms.join(" ");
        let exact = query.replacen("key00 key01", "key00_key01", 1);
        for raw in [&query, &exact] {
            let hits = Query::parse(raw).unwrap().best("src/lib.rs", &source);
            assert_eq!(hits[0].line, 1);
            assert!(hits[0].missing.is_empty(), "{:?}", hits[0].missing);
        }
        let commented = source.replace("key63", "\n    // key63");
        let hits = Query::parse(&exact).unwrap().best("src/lib.rs", &commented);
        assert_eq!(hits[0].missing, ["key63"]);
        assert!(Query::parse(&format!("{query} key64")).is_err());
    }

    #[test]
    fn action_synonyms_count_once_and_sentence_case_is_not_an_identifier() {
        for raw in ["rollback checkpoint", "撤回检查点", "rollback 撤回 检查点"] {
            let query = Query::parse(raw).unwrap();
            assert_eq!(query.terms.len(), 2, "{raw}");
            assert_eq!(query.actions.len(), 1, "{raw}");
            assert_eq!(query.terms.matches("undo_checkpoint").iter().count(), 2);
        }
        for raw in [
            "Trace call graph",
            "Windows job object stop",
            "Cache invalidation path",
        ] {
            assert!(Query::parse(raw).unwrap().identifiers.is_none(), "{raw}");
        }
        for raw in ["CallGraph", "readData", "LSP", "job_wait", "Read-Data"] {
            assert!(Query::parse(raw).unwrap().identifiers.is_some(), "{raw}");
        }
    }

    #[test]
    fn bounded_terms_behave_symmetrically_across_zh_en_and_mixed_queries() {
        let valid_lines = [
            "pub fn port_wait() {}",
            "struct PortWaiter;",
            "fn bind_port(wait_ms: u64) {}",
        ];
        let decoy_lines = [
            "pub fn report_import() { async_await(); }",
            "use crate::export::imported_data;",
            "fn awaiting_report() {}",
        ];
        for query in ["端口等待", "port wait", "port 等待", "端口 wait"] {
            let parsed = Query::parse(query).expect("parse bounded query");
            assert!(
                parsed.terms.len() == 2,
                "expected 2 terms for `{query}`, got {}",
                parsed.terms.len()
            );
            for line in valid_lines {
                let hits = parsed.terms.matches(line).iter().count();
                assert_eq!(
                    hits, 2,
                    "query `{query}` should match both terms on `{line}` (matched {hits})"
                );
            }
            for decoy in decoy_lines {
                let hits = parsed.terms.matches(decoy).iter().count();
                assert_eq!(
                    hits, 0,
                    "query `{query}` must not match decoy substrings on `{decoy}` (matched {hits})"
                );
            }
        }
    }
}

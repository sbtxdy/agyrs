use super::{Context, MAX_FILE_BYTES, WalkedFile, read_current_text};
use crate::diff_impact::callers::line_calls_symbol;
use crate::diff_impact::callers_filter::is_rust_inline_test_attr;
use agyrs_core::budget::{slice_safe_chars, slice_safe_chars_tail};
use agyrs_core::lang::is_test_path;
use agyrs_core::workspace::FileFingerprint;
use rayon::prelude::*;
use regex::{Regex, RegexSet, RegexSetBuilder};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

const ACTIONS: &[(&str, &str)] = &[
    ("失效", "invalidate|invalidation|invalidating"),
    ("过期", "expire|expiry|stale"),
    ("重建", "rebuild|reindex|rescan"),
    ("刷新", "refresh|reload"),
    ("清理", "clear|cleanup|evict|sweep"),
    ("监听", "watch|listen"),
    ("去重", "dedup|deduplicate"),
    ("分页", "page|paging|pagination|翻页"),
    ("回滚", "rollback|revert|撤回|undo"),
    ("取消", "cancel"),
    ("重命名", "rename"),
    ("删除", "delete|deletion|remove|removal|移除|去掉"),
    ("禁用", "disable|关闭"),
    ("启用", "enable|开启"),
    (
        "脱敏",
        "redact|mask_secret|mask_token|mask_credential|mask_sensitive",
    ),
    ("清洗", "scrub"),
];
const ALIASES: &[(&str, &str)] = &[
    ("钩子", "hook"),
    ("热重载", "hot[_-]?reload"),
    ("验证", "verify|validation"),
    ("校验", "verify|validate"),
    ("失败", "fail|error"),
    ("日志", "log"),
    ("缓存", "cache"),
    ("文件", "file|path"),
    ("路径", "path"),
    ("依赖", "dependency|dependencies|deps"),
    ("上下文", "context"),
    ("输出", "output|inline"),
    ("预算", "budget"),
    ("上限", "limit|cap|maximum"),
    ("索引", "index"),
    ("搜索", "search"),
    ("符号", "symbol"),
    ("端口", "port"),
    ("等待", "wait"),
    ("超时", "timeout"),
    ("配置", "config"),
    ("检查点", "checkpoint"),
    ("编码", "encoding|encode"),
    ("读取", "read"),
    ("写入", "write"),
    ("命令", "command"),
    ("执行", "exec|run"),
    ("审计", "audit"),
    ("凭据", "credential|secret"),
    ("环境变量", "env"),
    ("作业", "job"),
    ("工作区", "workspace"),
    ("宿主", "host"),
    ("插件", "plugin"),
    ("工具", "tool"),
    ("参数", "param|args"),
    ("权限", "permission"),
    ("构建", "build"),
];

pub(super) struct Query {
    terms: RegexSet,
    labels: Vec<String>,
    actions: RegexSet,
    change_verb: Option<usize>,
    first: Regex,
    literal: String,
    identifiers: Option<Regex>,
    paths: Vec<String>,
    multiple_files: bool,
}

struct RankedLine<'a> {
    score: usize,
    line: usize,
    source: &'a str,
    missing: Vec<usize>,
    exact: bool,
    scope: Vec<usize>,
}

impl Query {
    pub(super) fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.len() > 512 || raw.chars().any(char::is_control) {
            return Err("Expected task keywords up to 512 bytes on one line.".into());
        }
        enum ChangeVerb {
            None,
            One(String),
            Multiple,
        }
        let mut terms = Vec::new();
        let mut actions = Vec::new();
        let mut change_verb = ChangeVerb::None;
        let scan = raw
            .strip_prefix('请')
            .filter(|rest| !rest.is_empty() && !rest.starts_with('求'))
            .unwrap_or(raw);
        // Keep literal identifiers and paths before splitting them into searchable terms.
        let mut paths = Vec::new();
        let mut names = Vec::new();
        for token in scan.split(|ch: char| {
            !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '/' | '\\' | '.' | '-')
        }) {
            let token = token.trim_matches(['.', '/', '\\', '-']);
            if token.contains(['/', '\\', '.']) {
                paths.push(token.replace('\\', "/").to_ascii_lowercase());
            } else if token.contains(['_', '-'])
                || token.bytes().skip(1).any(|c| c.is_ascii_uppercase())
            {
                names.push(regex::escape(token));
            }
        }
        let identifiers = if names.is_empty() {
            None
        } else {
            Some(
                Regex::new(&format!(r"(?i)\b(?:{})\b", names.join("|")))
                    .map_err(|error| error.to_string())?,
            )
        };
        let mut tokenized = String::new();
        let mut ascii = false;
        let multiple_files = scan.contains("多文件");
        for ch in scan.replace("多文件", "文件").chars() {
            if ch.is_ascii() != ascii {
                tokenized.push(' ');
                ascii = ch.is_ascii();
            }
            tokenized.push(ch);
        }
        if !scan.is_ascii() {
            for phrase in ACTIONS
                .iter()
                .chain(ALIASES)
                .flat_map(|&(phrase, aliases)| {
                    std::iter::once(phrase)
                        .chain(aliases.split('|').filter(|alias| !alias.is_ascii()))
                })
                .chain(["帮我", "修复", "调整", "修改", "的问题", "问题"])
            {
                if tokenized.contains(phrase) {
                    tokenized = tokenized.replace(phrase, &format!(" {phrase} "));
                }
            }
        }
        tokenized.make_ascii_lowercase();
        for word in tokenized
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| !word.is_empty())
        {
            if matches!(
                word,
                "请" | "帮我" | "修复" | "调整" | "修改" | "的" | "问题" | "please" | "fix" | "the"
            ) {
                continue;
            }
            let before = terms.len();
            for (index, &(phrase, aliases)) in ACTIONS.iter().chain(ALIASES).enumerate() {
                // Mixed queries can repeat a tool-name component in Chinese.
                if word == phrase
                    || (aliases.split('|').any(|term| term == word)
                        && (index < ACTIONS.len() || scan.contains(phrase)))
                {
                    let aliases = if multiple_files && phrase == "文件" {
                        "files|paths"
                    } else {
                        bounded_term_pattern(aliases).unwrap_or(aliases)
                    };
                    let pattern = format!("{phrase}|{aliases}");
                    if matches!(phrase, "删除" | "禁用" | "启用") {
                        change_verb = match change_verb {
                            ChangeVerb::None => ChangeVerb::One(pattern.clone()),
                            ChangeVerb::One(prev) if prev == pattern => ChangeVerb::One(prev),
                            ChangeVerb::One(_) | ChangeVerb::Multiple => ChangeVerb::Multiple,
                        };
                    }
                    if index < ACTIONS.len() {
                        actions.push(pattern.clone());
                    }
                    terms.push((pattern, word.to_owned()));
                }
            }
            if terms.len() == before {
                let pattern = bounded_term_pattern(word)
                    .map(str::to_owned)
                    .unwrap_or_else(|| regex::escape(word));
                terms.push((pattern, word.to_owned()));
            }
        }
        terms.sort();
        terms.dedup_by(|left, right| left.0 == right.0);
        let (terms, labels): (Vec<_>, Vec<_>) = terms.into_iter().unzip();
        actions.sort();
        actions.dedup();
        if !(1..=64).contains(&terms.len()) {
            return Err("Expected 1..=64 distinct task keywords.".into());
        }
        let change_verb = match change_verb {
            ChangeVerb::One(verb) => terms.iter().position(|term| term == &verb),
            ChangeVerb::None | ChangeVerb::Multiple => None,
        };
        Ok(Self {
            identifiers,
            paths,
            multiple_files,
            change_verb,
            actions: RegexSetBuilder::new(actions)
                .case_insensitive(true)
                .build()
                .map_err(|error| error.to_string())?,
            first: Regex::new(&format!("(?i){}", terms.join("|")))
                .map_err(|error| error.to_string())?,
            terms: RegexSetBuilder::new(terms)
                .case_insensitive(true)
                .build()
                .map_err(|error| error.to_string())?,
            literal: raw.to_lowercase(),
            labels,
        })
    }

    // Only untranslated Chinese fragments may be missing together. Keep all
    // dictionary terms and at least two distinct clues on the line or its path.
    fn allows_phrase_fallback(&self, absent: &[usize]) -> bool {
        self.change_verb.is_none()
            && self.terms.len() >= absent.len() + 2
            && absent.iter().all(|&i| {
                let label = &self.labels[i];
                self.terms.patterns()[i] == *label
                    && label
                        .chars()
                        .all(|ch| matches!(ch, '\u{4e00}'..='\u{9fff}'))
            })
    }

    fn best(&self, path: &str, text: &str) -> Vec<Hit> {
        let group = if path.ends_with(".md") {
            if path.starts_with("specs/")
                || path.ends_with("AGENTS.md")
                || path.ends_with("CONTRIBUTING.md")
            {
                Group::Rule
            } else {
                Group::Doc
            }
        } else if is_test_path(Path::new(path)) || path.starts_with("tests/") {
            Group::Test
        } else {
            Group::Code
        };
        let path_terms = self.terms.matches(path);
        let file_terms = self.terms.matches(text);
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
        if !path_match && !has_identifier && !file_terms.matched_any() {
            return Vec::new();
        }
        let absent: Vec<_> = (0..self.terms.len())
            .filter(|&index| !file_terms.matched(index) && !path_terms.matched(index))
            .collect();
        let fallback = !path_match && !has_identifier && absent.len() > 1;
        if fallback && (group != Group::Code || !self.allows_phrase_fallback(&absent)) {
            return Vec::new();
        }
        let mut best: [Option<RankedLine<'_>>; 2] = [None, None];
        let mut test_module = false;
        let mut test_attr = false;
        let entry = matches!(
            path.rsplit('/').next(),
            Some("mod.rs" | "lib.rs" | "__init__.py" | "index.ts" | "index.js")
        );
        let lines: Vec<_> = text.lines().collect();
        for (index, &raw) in lines.iter().enumerate() {
            let line = raw.trim();
            if group == Group::Code && path.ends_with(".rs") {
                if raw.starts_with('}') {
                    test_module = false;
                }
                if raw.starts_with("#[") {
                    test_attr |= is_rust_inline_test_attr(raw);
                } else if !raw.starts_with(char::is_whitespace)
                    && !line.is_empty()
                    && !line.starts_with("//")
                {
                    test_module = raw.starts_with("mod tests {") || test_attr;
                    test_attr = false;
                }
            }
            let matches = self.terms.matches(line);
            let name = declaration_name(line);
            if !matches.matched_any() && !(path_match && (name.is_some() || index == 0)) {
                continue;
            }
            let identifier = self.identifiers.as_ref().and_then(|re| re.find(line));
            let declared = name.is_some_and(|name| {
                self.identifiers
                    .as_ref()
                    .is_some_and(|re| re.is_match(name))
            });
            let plural = self.multiple_files
                && name.is_some_and(|s| s.contains("paths") || s.contains("files"));
            let exact = path_match
                || plural
                || identifier.is_some()
                    && (declared || self.actions.is_empty() || self.actions.is_match(line));
            let count = matches.iter().count();
            let coverage = (0..self.terms.len())
                .filter(|&term| matches.matched(term) || path_terms.matched(term))
                .count();
            let action = name.is_some_and(|name| self.actions.is_match(name));
            let condition =
                line.starts_with("if ") || line.starts_with("&& ") || line.starts_with("|| ");
            let mut score = coverage * 60 + count * 20 + path_terms.iter().count() * 12;
            let mut gap = absent.first().copied();
            if !exact && gap.is_none() && coverage < self.terms.len() && group != Group::Rule {
                let nearby = if self.terms.len() <= 2 || group == Group::Doc {
                    &lines[index.saturating_sub(8)..lines.len().min(index + 16)]
                } else if name.is_some() || condition && coverage + 1 == self.terms.len() {
                    local_context(&lines, index, name.is_some())
                } else {
                    &[][..]
                };
                if (action || coverage >= 2)
                    && (0..self.terms.len()).all(|term| {
                        path_terms.matched(term)
                            || matches.matched(term)
                            || nearby
                                .iter()
                                .any(|line| self.terms.matches(line).matched(term))
                    })
                {
                    if self.terms.len() <= 2 {
                        score += 35;
                    }
                } else if group == Group::Code && !test_module && coverage + 1 == self.terms.len() {
                    gap = (0..self.terms.len())
                        .find(|&term| !path_terms.matched(term) && !matches.matched(term));
                } else {
                    continue;
                }
            }
            if fallback {
                if test_module
                    || line.starts_with(['/', '#'])
                    || line.starts_with("* ")
                    || coverage + absent.len() != self.terms.len()
                {
                    continue;
                }
            } else if !exact
                && let Some(term) = gap
                && (coverage + 1 != self.terms.len()
                    || self.change_verb.is_some_and(|verb| verb != term)
                    || coverage == 1 && !name.is_some_and(|name| self.terms.is_match(name)))
            {
                continue;
            }
            let missing: Vec<_> = if exact {
                if path_match {
                    score += 430;
                }
                if identifier.is_some() {
                    score += 175;
                }
                if declared || plural && action {
                    score += 350;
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
                let implementation =
                    if (declared || plural && action) && coverage < self.terms.len() {
                        declaration_context(&lines, index)
                    } else {
                        &[]
                    };
                (0..self.terms.len())
                    .filter(|&term| {
                        !(matches.matched(term)
                            || path_terms.matched(term)
                            || parameter_key && self.labels[term] == "参数"
                            || implementation.iter().any(|line| {
                                !line.trim_start().starts_with(['/', '#', '*'])
                                    && self.terms.matches(line).matched(term)
                            }))
                    })
                    .collect()
            } else if fallback {
                absent.clone()
            } else {
                gap.into_iter().collect()
            };
            if line.to_lowercase().contains(&self.literal) {
                score += 25;
            }
            if let Some(name) = name {
                score += 20;
                if group == Group::Test || test_module {
                    score += 45;
                } else if group == Group::Code {
                    let named = self.terms.matches(name).iter().count();
                    score += named * 25;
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
            let slot = &mut best[usize::from(test_module)];
            if slot.as_ref().is_none_or(|previous| {
                (missing.is_empty(), exact, score)
                    > (previous.missing.is_empty(), previous.exact, previous.score)
            }) {
                *slot = Some(RankedLine {
                    score,
                    line: index + 1,
                    source: line,
                    missing,
                    exact,
                    scope: (0..self.terms.len())
                        .filter(|&term| matches.matched(term) || path_terms.matched(term))
                        .collect(),
                });
            }
        }
        best.into_iter()
            .zip([group, Group::Test])
            .filter_map(|(candidate, group)| {
                let candidate = candidate?;
                Some(Hit {
                    path: path.into(),
                    line: candidate.line,
                    score: candidate.score,
                    group,
                    infer: candidate.missing.is_empty()
                        || candidate.missing.len() == 1 && candidate.scope.len() >= 3,
                    missing: candidate
                        .missing
                        .into_iter()
                        .map(|index| self.labels[index].as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    exact: candidate.exact,
                    fallback,
                    scope: candidate.scope,
                    excerpt: self
                        .excerpt(candidate.source)
                        .unwrap_or_else(|| slice_safe_chars(candidate.source, 200).to_owned()),
                })
            })
            .collect()
    }

    fn excerpt(&self, source: &str) -> Option<String> {
        let start = self
            .first
            .find_iter(source)
            .take(32)
            .max_by_key(|found| {
                let tail = slice_safe_chars(&source[found.start()..], 48);
                (
                    self.terms.matches(tail).iter().count(),
                    Reverse(found.start()),
                )
            })?
            .start();
        let left = slice_safe_chars_tail(&source[..start], 40);
        let fragment = &source[start - left.len()..];
        let excerpt = slice_safe_chars(fragment, 200);
        let prefix = if left.len() < start { "…" } else { "" };
        let suffix = if fragment.len() > excerpt.len() {
            "…"
        } else {
            ""
        };
        Some(format!("{prefix}{excerpt}{suffix}"))
    }
}

fn bounded_term_pattern(word: &str) -> Option<&'static str> {
    // Match identifier starts and CamelCase, avoiding report, import and await.
    match word {
        "port" => Some(r"(?:^|[^a-z])port|(?-i:Port)"),
        "wait" => Some(r"(?:^|[^a-z])wait|(?-i:Wait)"),
        _ => None,
    }
}

fn indent_width(line: &str) -> usize {
    line.bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .map(|b| if b == b'\t' { 4 } else { 1 })
        .sum()
}

// Longer queries can use a declaration's body or a branch's setup, but must
// not collect missing terms from a neighboring function.
fn local_context<'a>(lines: &'a [&str], index: usize, declaration: bool) -> &'a [&'a str] {
    let (start, stop_indent) = if declaration {
        if lines[index].trim_end().ends_with(['}', ';']) {
            return &lines[index..=index];
        }
        (index, indent_width(lines[index]))
    } else {
        let fallback = index.saturating_sub(8);
        if let Some(decl) = (fallback..index)
            .rev()
            .find(|&i| declaration_name(lines[i]).is_some())
        {
            (decl, indent_width(lines[decl]))
        } else {
            (fallback, indent_width(lines[index]).saturating_sub(1))
        }
    };
    let end = lines.len().min(index + 33);
    let stop = (index + 1..end).find(|&i| {
        (lines[i].trim() == "}" && indent_width(lines[i]) <= stop_indent)
            || declaration_name(lines[i]).is_some()
    });
    &lines[start..stop.unwrap_or(end)]
}

// A one-line wrapper can delegate the action to a nearby implementation.
// Require a call to its name before considering that declaration's body.
fn declaration_context<'a>(lines: &'a [&str], index: usize) -> &'a [&'a str] {
    let body = local_context(lines, index, true);
    if let [_, call] = body
        && !call.trim_start().starts_with(['/', '#'])
        && let Some(helper) = (index.saturating_sub(32)..lines.len().min(index + 33)).find(|&i| {
            i != index
                && declaration_name(lines[i])
                    .is_some_and(|name| !name.is_empty() && line_calls_symbol(call, name))
        })
    {
        return local_context(lines, helper, true);
    }
    body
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

#[derive(PartialEq)]
pub(super) enum Group {
    Code,
    Rule,
    Test,
    Doc,
}

pub(super) struct Hit {
    pub path: String,
    pub line: usize,
    pub group: Group,
    score: usize,
    pub infer: bool,
    fallback: bool,
    missing: String,
    exact: bool,
    scope: Vec<usize>,
    excerpt: String,
}

impl Hit {
    pub fn render(&self, owner: Option<(String, usize)>) -> String {
        let name = owner
            .map(|(name, line)| format!("{name} (L{line})  "))
            .unwrap_or_default();
        let confidence = if self.missing.is_empty() {
            String::new()
        } else {
            format!("[weak match; missing: {}] ", self.missing)
        };
        format!(
            "{confidence}{}:{}  {name}{}",
            self.path, self.line, self.excerpt
        )
    }
}

pub(super) fn search(context: &mut Context<'_>, files: &[WalkedFile], query: &Query) -> Vec<Hit> {
    let mut cached: HashMap<String, (Arc<str>, FileFingerprint)> = HashMap::new();
    if let Some(engine) = context.engine {
        let repo = engine.get_or_create_repo(context.root);
        if repo.root() == context.root {
            repo.sync_if_needed(false);
            let state = repo.read_state();
            if state.has_healthy_catalog() {
                for file in files {
                    if let Some(index) = state.path_to_idx.get(&file.rel_path) {
                        let indexed = &state.files[*index];
                        if let Some(text) = &indexed.text {
                            cached.insert(
                                file.rel_path.clone(),
                                (Arc::clone(text), indexed.fingerprint),
                            );
                        }
                    }
                }
            }
        }
    }
    let results: Vec<_> = files
        .par_iter()
        .map(|file| {
            if Instant::now() >= context.deadline {
                return None;
            }
            let source = cached
                .get(&file.rel_path)
                .map(|(text, fp)| (text.as_ref(), *fp));
            let (text, _) = read_current_text(&file.abs_path, MAX_FILE_BYTES, source)?;
            Some(query.best(&file.rel_path, &text))
        })
        .collect();
    context.incomplete |= results.iter().any(Option::is_none);
    let mut hits: Vec<_> = results.into_iter().flatten().flatten().collect();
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
    if query.terms.len() >= 4 {
        let mut frequency = vec![0usize; query.terms.len()];
        for term in hits.iter().flat_map(|hit| &hit.scope) {
            frequency[*term] += 1;
        }
        for hit in &mut hits {
            // Rank distinctive terms higher within the same declaration/path coverage.
            hit.score += hit
                .scope
                .iter()
                .map(|&term| 20 / frequency[term])
                .sum::<usize>();
        }
    }
    hits.sort_by_key(|hit| Reverse((hit.missing.is_empty(), hit.score)));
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
            Reverse((hit.missing.is_empty(), hit.score + affinity))
        });
    }
    hits
}

#[cfg(test)]
mod dictionary_contract_tests {
    use super::*;
    use std::collections::HashSet;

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

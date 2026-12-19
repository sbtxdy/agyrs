//! Task query parsing, bilingual engineering synonyms, and word-boundary matching.

use super::{MatchedLine, retrieval, term_indices};
use agyrs_core::budget::{slice_safe_chars, slice_safe_chars_tail};
use regex::{Regex, RegexSet, RegexSetBuilder};
use std::cmp::Reverse;

pub(super) const ACTIONS: &[(&str, &str)] = &[
    ("失效", "invalidate|invalidation|invalidating"),
    ("过期", "expire|expiry|stale"),
    ("重建", "rebuild|reindex|rescan"),
    ("刷新", "refresh|reload"),
    ("清理", "clear|cleanup|evict|sweep"),
    ("复用", "reuse|reused|reusing|重用"),
    ("截断", "truncate|truncated|truncation|truncating"),
    ("降级", "fallback|回退"),
    ("合并", "merge|merging|coalesce|coalescing"),
    ("释放", "release|evict|reclaim|回收"),
    ("监听", "watch|listen"),
    ("去重", "dedup|deduplicate"),
    ("分页", "page|paging|pagination|翻页"),
    ("回滚", "rollback|revert|撤回|undo"),
    ("取消", "cancel"),
    ("重命名", "rename"),
    ("安装", "install|setup|装配"),
    ("排序", "rank|sort|排名"),
    ("同步", "sync|update|更新"),
    ("续读", "resume|cursor|continuation"),
    ("预演", "dry[_-]?run|preview"),
    ("删除", "delete|deletion|remove|removal|移除|去掉"),
    ("禁用", "disable|关闭"),
    ("启用", "enable|开启"),
    (
        "脱敏",
        "redact|mask_secret|mask_token|mask_credential|mask_sensitive",
    ),
    ("清洗", "scrub"),
];

pub(super) const ALIASES: &[(&str, &str)] = &[
    ("钩子", "hook"),
    ("热重载", "hot[_-]?reload"),
    ("验证", "verify|validation"),
    ("校验", "verify|validate"),
    ("失败", "fail|error"),
    ("日志", "log"),
    ("缓存", "cache"),
    ("并发", "concurrent|concurrency|parallel"),
    ("锁竞争", "contention|lock"),
    ("增量", "incremental"),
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
    ("事务", "transaction"),
    ("编码", "encoding|encode|decode|charset|乱码"),
    ("工作流", "work[_-]?flow"),
    ("卡住", "hang|block|wait|阻塞"),
    ("误报", "false[_-]?positive|filter"),
    ("漏报", "false[_-]?negative|missing|filter"),
    ("读取", "read"),
    ("写入", "write"),
    ("命令", "command"),
    ("执行", "exec|run"),
    ("审计", "audit"),
    ("凭据", "credential|secret"),
    ("环境变量", "env"),
    ("作业", "job"),
    ("工作区", "workspace"),
    ("宿主", "host|profile"),
    ("插件", "plugin"),
    ("工具", "tool"),
    ("参数", "param|args"),
    ("权限", "permission"),
    ("构建", "build"),
];

const OPTIMIZATION: &str = "优化|加速|性能|optimi[sz](?:e|ation|ing)|performance|fast[ _-]?path";

fn is_optimization_word(word: &str) -> bool {
    matches!(
        word,
        "优化"
            | "加速"
            | "性能"
            | "optimize"
            | "optimise"
            | "optimized"
            | "optimised"
            | "optimizing"
            | "optimising"
            | "optimization"
            | "optimisation"
            | "performance"
            | "accelerate"
            | "speedup"
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ChangeVerb {
    None,
    One(usize),
    Multiple,
}

pub(in crate::task_context) struct Query {
    pub(super) terms: RegexSet,
    pub(super) words: RegexSet,
    pub(super) labels: Vec<String>,
    literal_ascii: u64,
    compound_names: Vec<String>,
    pub(super) actions: RegexSet,
    pub(super) optimization_hint: Option<Regex>,
    pub(super) change_verb: ChangeVerb,
    first: Regex,
    pub(super) literal: String,
    pub(super) identifiers: Option<Regex>,
    pub(super) test_identifiers: Option<Regex>,
    pub(super) paths: Vec<String>,
    pub(super) multiple_files: bool,
}

impl Query {
    pub(in crate::task_context) fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.len() > 512 || raw.chars().any(char::is_control) {
            return Err("Expected task keywords up to 512 bytes on one line.".into());
        }
        enum ParsedChangeVerb {
            None,
            One(String),
            Multiple,
        }
        let mut terms = Vec::new();
        let mut actions = Vec::new();
        let mut optimization = None;
        let mut change_verb = ParsedChangeVerb::None;
        let scan = raw
            .strip_prefix('请')
            .filter(|rest| !rest.is_empty() && !rest.starts_with('求'))
            .unwrap_or(raw);
        // Keep literal identifiers and paths before splitting them into searchable terms.
        let mut paths = Vec::new();
        let mut names = Vec::new();
        let mut compound_names = Vec::new();
        for token in scan.split(|ch: char| {
            !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '/' | '\\' | '.' | '-')
        }) {
            let token = token.trim_matches(['.', '/', '\\', '-']);
            let separated = token.contains(['_', '-']);
            if token.contains(['/', '\\', '.']) {
                paths.push(token.replace('\\', "/").to_ascii_lowercase());
            } else if separated || token.bytes().skip(1).any(|c| c.is_ascii_uppercase()) {
                names.push(regex::escape(token));
                if !separated && retrieval::identifier_words(token).nth(1).is_some() {
                    compound_names.push(token.to_owned());
                }
            }
        }
        let names = names.join("|");
        let identifier_pattern = |left: &str, right: &str| {
            (!names.is_empty())
                .then(|| Regex::new(&format!("(?i){left}(?:{names}){right}")))
                .transpose()
                .map_err(|error| error.to_string())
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
                .chain([
                    "帮我",
                    "修复",
                    "调整",
                    "修改",
                    "的问题",
                    "问题",
                    "优化",
                    "加速",
                    "性能",
                ])
            {
                if tokenized.contains(phrase) {
                    tokenized = tokenized.replace(phrase, &format!(" {phrase} "));
                }
            }
        }
        let tokenized = retrieval::identifier_words(&tokenized)
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>();
        for word in tokenized.iter().map(String::as_str) {
            if matches!(
                word,
                "请" | "帮我"
                    | "修复"
                    | "调整"
                    | "修改"
                    | "的"
                    | "问题"
                    | "please"
                    | "fix"
                    | "the"
                    | "for"
                    | "and"
                    | "with"
                    | "of"
                    | "to"
                    | "in"
                    | "on"
                    | "at"
                    | "by"
                    | "from"
                    | "an"
                    | "or"
            ) {
                continue;
            }
            if is_optimization_word(word) {
                optimization = Some(word);
                continue;
            }
            // Prefer exact phrases, then aliases whose Chinese phrase appears in the query,
            // so shared English aliases (e.g. evict) collapse into the mentioned action.
            let matched_entry =
                ACTIONS
                    .iter()
                    .chain(ALIASES)
                    .enumerate()
                    .find(|&(_, &(phrase, _))| word == phrase)
                    .or_else(|| {
                        ACTIONS.iter().chain(ALIASES).enumerate().find(
                            |&(_, &(phrase, aliases))| {
                                (!word.is_ascii() || scan.contains(phrase))
                                    && aliases.split('|').any(|term| term == word)
                            },
                        )
                    })
                    .or_else(|| {
                        ACTIONS
                            .iter()
                            .enumerate()
                            .find(|&(_, &(_, aliases))| aliases.split('|').any(|term| term == word))
                    });
            if let Some((index, &(phrase, aliases))) = matched_entry {
                let aliases = if multiple_files && phrase == "文件" {
                    "files|paths"
                } else {
                    bounded_term_pattern(aliases).unwrap_or(aliases)
                };
                let pattern = format!("{phrase}|{aliases}");
                if matches!(phrase, "删除" | "禁用" | "启用") {
                    change_verb = match change_verb {
                        ParsedChangeVerb::None => ParsedChangeVerb::One(pattern.clone()),
                        ParsedChangeVerb::One(prev) if prev == pattern => {
                            ParsedChangeVerb::One(prev)
                        }
                        ParsedChangeVerb::One(_) | ParsedChangeVerb::Multiple => {
                            ParsedChangeVerb::Multiple
                        }
                    };
                }
                if index < ACTIONS.len() {
                    actions.push(pattern.clone());
                }
                terms.push((pattern, word.to_owned(), false));
            } else if let Some(bounded) = bounded_term_pattern(word) {
                terms.push((bounded.to_owned(), word.to_owned(), false));
            } else {
                let pattern = singular_stem(word)
                    .map(|stem| format!("{}s?", regex::escape(stem)))
                    .unwrap_or_else(|| regex::escape(word));
                terms.push((pattern, word.to_owned(), word.is_ascii()));
            }
        }
        terms.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        terms.dedup_by(|left, right| left.0 == right.0);
        actions.sort();
        actions.dedup();
        let keyword_count = terms.len() + usize::from(optimization.is_some());
        if !(1..=u64::BITS as usize).contains(&keyword_count) {
            return Err("Expected 1..=64 distinct task keywords.".into());
        }
        // A standalone optimization query needs a search term. With a subject,
        // use it only to rank candidates that already match that subject.
        if terms.is_empty()
            && let Some(word) = optimization.take()
        {
            terms.push((OPTIMIZATION.to_owned(), word.to_owned(), false));
        }
        let mut patterns = Vec::with_capacity(terms.len());
        let mut labels = Vec::with_capacity(terms.len());
        let mut literal_ascii = 0u64;
        for (index, (pattern, label, is_literal_ascii)) in terms.into_iter().enumerate() {
            if is_literal_ascii {
                literal_ascii |= 1 << index;
            }
            patterns.push(pattern);
            labels.push(label);
        }
        let change_verb = match change_verb {
            ParsedChangeVerb::One(verb) => patterns
                .iter()
                .position(|term| term == &verb)
                .map_or(ChangeVerb::None, ChangeVerb::One),
            ParsedChangeVerb::None => ChangeVerb::None,
            ParsedChangeVerb::Multiple => ChangeVerb::Multiple,
        };
        Ok(Self {
            identifiers: identifier_pattern(r"\b", r"\b")?,
            test_identifiers: identifier_pattern("(?:^|_)", "(?:_|$)")?,
            paths,
            multiple_files,
            change_verb,
            optimization_hint: optimization
                .map(|_| Regex::new(&format!("(?i){OPTIMIZATION}")))
                .transpose()
                .map_err(|error| error.to_string())?,
            actions: RegexSetBuilder::new(actions)
                .case_insensitive(true)
                .build()
                .map_err(|error| error.to_string())?,
            first: Regex::new(&format!("(?i){}", patterns.join("|")))
                .map_err(|error| error.to_string())?,
            words: RegexSetBuilder::new(patterns.iter().map(|pattern| format!("^(?:{pattern})$")))
                .case_insensitive(true)
                .build()
                .map_err(|error| error.to_string())?,
            terms: RegexSetBuilder::new(patterns)
                .case_insensitive(true)
                .build()
                .map_err(|error| error.to_string())?,
            literal: raw.to_lowercase(),
            labels,
            literal_ascii,
            compound_names,
        })
    }

    fn term_mask(&self, text: &str) -> u64 {
        let matches = self.terms.matches(text);
        if !matches.matched_any() {
            return 0;
        }
        matches.iter().fold(0, |mask, term| mask | (1 << term))
    }

    // Substrings select candidate lines. Only supported words can establish
    // code coverage, including the gaps reported when no candidate ranks.
    pub(super) fn line_terms(&self, line: &str, production: bool) -> u64 {
        let potential = self.term_mask(line);
        if !production || potential & self.literal_ascii == 0 {
            return potential;
        }
        let supported = self.supported_body_terms(line, potential);
        if supported != potential
            && let Some(name) = super::declaration_name(line)
        {
            return supported | (self.decl_name_terms(name) & potential);
        }
        supported
    }

    // A folded identifier may borrow its query spelling's word boundaries:
    // PowerShell lets powershell supply power and shell, but never pow.
    fn literal_words<'a>(&'a self, text: &'a str) -> impl Iterator<Item = &'a str> {
        retrieval::identifier_words(text)
            .filter(|word| word.is_ascii())
            .flat_map(|word| {
                let parts = self
                    .compound_names
                    .iter()
                    .filter(move |name| name.eq_ignore_ascii_case(word))
                    .flat_map(|name| retrieval::identifier_words(name));
                std::iter::once(word).chain(parts)
            })
    }

    fn supported_body_terms(&self, text: &str, potential: u64) -> u64 {
        self.supported_terms(text, potential, literal_word_matches)
    }

    // Dictionary patterns may span several words, e.g. dry_run. Check word
    // boundaries only for the literal English terms in the matched set.
    fn supported_terms(
        &self,
        text: &str,
        potential: u64,
        matches: impl Fn(&str, &str) -> bool,
    ) -> u64 {
        let mut supported = potential & !self.literal_ascii;
        let ascii_needed = potential & self.literal_ascii;
        if ascii_needed == 0 {
            return supported;
        }
        for word in self.literal_words(text) {
            for term in term_indices(ascii_needed & !supported) {
                if matches(word, &self.labels[term]) {
                    supported |= 1 << term;
                }
            }
            if supported == potential {
                break;
            }
        }
        supported
    }

    // Accept exact/plural/agentive matches on a declaration's own name (e.g.
    // parse<->parser, check<->checker) and CamelCase-to-snake_case identifiers,
    // without allowing past-participle collisions like check<->checked.
    pub(super) fn decl_name_terms(&self, name: &str) -> u64 {
        self.matched_name_terms(name, decl_word_matches)
    }

    // Accept job/jobs, edit/editing and CamelCase-to-snake_case identifiers
    // (PowerShell -> powershell), while rejecting unrelated prefixes like
    // for->format or line->outline.
    pub(super) fn name_terms(&self, text: &str) -> u64 {
        self.matched_name_terms(text, name_word_matches)
    }

    fn matched_name_terms(&self, text: &str, matches: impl Fn(&str, &str) -> bool) -> u64 {
        // A shorter name (parse) can support a longer query term (parser).
        self.supported_terms(text, self.term_mask(text) | self.literal_ascii, matches)
    }

    pub(super) fn missing_in_body(&self, lines: &[MatchedLine<'_>], mut missing: u64) -> u64 {
        for line in lines {
            let potential = line.terms & missing;
            if potential == 0 || retrieval::is_comment(line.raw.trim_start()) {
                continue;
            }
            missing &= !self.supported_body_terms(line.raw, potential);
            if missing == 0 {
                break;
            }
        }
        missing
    }

    // Only untranslated Chinese fragments may be missing together. Keep all
    // dictionary terms and at least two distinct clues on the line or its path.
    pub(super) fn allows_phrase_fallback(&self, absent: u64) -> bool {
        self.change_verb == ChangeVerb::None
            && self.terms.len() >= absent.count_ones() as usize + 2
            && term_indices(absent).all(|i| {
                let label = &self.labels[i];
                self.terms.patterns()[i] == *label
                    && label
                        .chars()
                        .all(|ch| matches!(ch, '\u{4e00}'..='\u{9fff}'))
            })
    }

    pub(super) fn excerpt(&self, source: &str) -> Option<String> {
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

fn is_ascii_alpha(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphabetic())
}

fn singular_stem(word: &str) -> Option<&str> {
    let stem = word.strip_suffix(['s', 'S'])?;
    if stem.len() >= 3 && is_ascii_alpha(word) && !stem.ends_with(['s', 'S', 'u', 'U', 'i', 'I']) {
        Some(stem)
    } else {
        None
    }
}

fn literal_word_matches(word: &str, label: &str) -> bool {
    word.eq_ignore_ascii_case(label)
        || singular_stem(word).is_some_and(|stem| stem.eq_ignore_ascii_case(label))
        || singular_stem(label).is_some_and(|stem| stem.eq_ignore_ascii_case(word))
}

fn decl_word_matches(word: &str, label: &str) -> bool {
    if literal_word_matches(word, label) {
        return true;
    }
    if !is_ascii_alpha(word) || !is_ascii_alpha(label) {
        return false;
    }
    let (short, long) = if word.len() <= label.len() {
        (word, label)
    } else {
        (label, word)
    };
    short.len() >= 4
        && long
            .get(..short.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(short))
        && (long[short.len()..].eq_ignore_ascii_case("r")
            || long[short.len()..].eq_ignore_ascii_case("er"))
}

fn name_word_matches(word: &str, label: &str) -> bool {
    if literal_word_matches(word, label) {
        return true;
    }
    if !is_ascii_alpha(word) || !is_ascii_alpha(label) {
        return false;
    }
    let (short, long) = if word.len() <= label.len() {
        (word, label)
    } else {
        (label, word)
    };
    if short.len() < 3 {
        return false;
    }
    if long
        .get(..short.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(short))
    {
        let suffix = &long[short.len()..];
        if suffix.eq_ignore_ascii_case("s")
            || suffix.eq_ignore_ascii_case("es")
            || suffix.eq_ignore_ascii_case("d")
            || suffix.eq_ignore_ascii_case("ed")
            || suffix.eq_ignore_ascii_case("r")
            || suffix.eq_ignore_ascii_case("er")
            || suffix.eq_ignore_ascii_case("ing")
        {
            return true;
        }
    }
    if let Some(base) = short.strip_suffix(['e', 'E'])
        && base.len() >= 3
        && long
            .get(..base.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(base))
        && long[base.len()..].eq_ignore_ascii_case("ing")
    {
        return true;
    }
    false
}

fn bounded_term_pattern(word: &str) -> Option<&'static str> {
    // Match identifier starts and CamelCase, avoiding report, await and block.
    match word {
        "port" => Some(r"(?:^|[^a-z])port|(?-i:Port)"),
        "install|setup|装配" => Some(r"(?:^|[^a-z])(?:install|setup)|(?-i:Install|Setup)|装配"),
        "sync|update|更新" => Some(r"(?:^|[^a-z])sync|(?-i:Sync)|update|更新"),
        "hang|block|wait|阻塞" => {
            Some(r"(?:^|[^a-z])(?:hang|block|wait)|(?-i:Hang|Block|Wait)|阻塞")
        }
        "host|profile" => Some(r"(?:^|[^a-z])host|(?-i:Host)|profile"),
        "wait" => Some(r"(?:^|[^a-z])wait|(?-i:Wait)"),
        "lock" => Some(r"(?:^|[^a-z])lock|(?-i:Lock)"),
        "contention|lock" => Some(r"contention|(?:^|[^a-z])lock|(?-i:Lock)"),
        _ => None,
    }
}

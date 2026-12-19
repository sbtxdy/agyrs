//! Query-local identifier statistics and one-hop links from repository terminology.
//! The existing bounded walk supplies all targets. A document cannot request a read.

use super::{Group, Hit, MatchedLine, Query, declaration_name, term_indices};
use crate::task_context::impact::common_entry;
use crate::task_context::{Context, MAX_FILE_BYTES, WalkedFile, read_current_text};
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint};
use rayon::prelude::*;
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

const MAX_DECLARATIONS: usize = 64;
const MAX_LINKS_PER_FILE: usize = 12;
const MAX_LINK_KEYS: usize = 256;
const MAX_KEY_BYTES: usize = 128;

fn is_readme(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.eq_ignore_ascii_case("README")
        || name.to_ascii_lowercase().starts_with("readme.")
            && (name.ends_with(".rst")
                || name.ends_with(".txt")
                || detect_file_lang(Path::new(name)) == Some(FileLang::Markdown))
}

pub(in crate::task_context) fn is_document(path: &str) -> bool {
    detect_file_lang(Path::new(path)) == Some(FileLang::Markdown) || is_readme(path)
}

// Keep numbered identifiers (key00, sha256) intact. Split lower-to-upper
// transitions and the final capital of an acronym followed by a lowercase word.
pub(super) fn identifier_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .flat_map(|mut token| {
            std::iter::from_fn(move || {
                if token.is_empty() {
                    return None;
                }
                let bytes = token.as_bytes();
                let cut = (1..bytes.len())
                    .find(|&i| {
                        let prev = bytes[i - 1];
                        let cur = bytes[i];
                        (prev.is_ascii() != cur.is_ascii() && token.is_char_boundary(i))
                            || (cur.is_ascii_uppercase()
                                && (prev.is_ascii_lowercase()
                                    || prev.is_ascii_digit()
                                    || prev.is_ascii_uppercase()
                                        && bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase)))
                    })
                    .unwrap_or(bytes.len());
                let (word, tail) = token.split_at(cut);
                token = tail;
                Some(word)
            })
        })
}

pub(super) fn is_comment(line: &str) -> bool {
    line.starts_with("//")
        || line.starts_with("/*")
        || line.starts_with("* ")
        || line.starts_with('#') && !line.starts_with("#[")
        || line.starts_with("-- ")
        || line.starts_with("\"\"\"")
        || line.starts_with("'''")
}

struct Clue {
    line: usize,
    terms: u64,
    excerpt: String,
}

struct Association {
    key: String,
    line: usize,
    terms: u64,
}

struct Document<'a> {
    path: &'a str,
    revision: String,
    hits: Vec<Hit>,
    length: usize,
    counts: Vec<u32>,
    matched: u64,
    clue: Option<Clue>,
    links: Vec<Association>,
    declarations: Vec<(String, usize)>,
}

impl<'a> Document<'a> {
    fn collect(context: &Context<'_>, query: &Query, path: &'a str, text: &str) -> Option<Self> {
        let group = Group::for_path(path);
        let path_terms = query.name_terms(path);
        let has_terms = query.terms.is_match(text);
        let mut doc = Self {
            path,
            revision: content_rev(&normalize_crlf_cow(text)),
            hits: Vec::new(),
            length: 0,
            counts: vec![0; query.terms.len()],
            matched: path_terms,
            clue: None,
            links: Vec::new(),
            declarations: Vec::new(),
        };
        let guide = is_readme(path)
            || path
                .rsplit('/')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("AGENTS.md"));
        doc.count_words(query, path, path_terms);
        let mut lines = Vec::new();
        let mut pending_comment = None;
        let mut tests = super::InlineTests::default();
        let rust_source = group == Group::Code && path.ends_with(".rs");
        for (index, raw) in text.lines().enumerate() {
            if index.is_multiple_of(256) && context.expired() {
                return None;
            }
            let line = raw.trim();
            let production = group == Group::Code && !(rust_source && tests.observe(raw));
            let terms = if has_terms {
                query.line_terms(line, production)
            } else {
                0
            };
            doc.count_words(query, line, terms);
            if has_terms || path_terms != 0 {
                lines.push(MatchedLine { raw, terms });
            }
            if production
                && doc.declarations.len() < MAX_DECLARATIONS
                && let Some(name) = declaration_name(line)
                && !name.is_empty()
                && name.len() <= MAX_KEY_BYTES
            {
                doc.declarations.push((name.into(), index + 1));
                if let Some((number, terms)) = pending_comment.take()
                    && doc.links.len() < MAX_LINKS_PER_FILE
                    && !common_entry(name)
                {
                    doc.links.push(Association {
                        key: format!("{path}#{name}"),
                        line: number,
                        terms,
                    });
                }
            }
            if !line.starts_with("#[") {
                pending_comment = None;
            }
            if terms == 0 {
                continue;
            }
            doc.matched |= terms;
            let scope = terms | path_terms;
            if doc
                .clue
                .as_ref()
                .is_none_or(|old| scope.count_ones() > old.terms.count_ones())
            {
                doc.clue = Some(Clue {
                    line: index + 1,
                    terms: scope,
                    excerpt: query
                        .excerpt(line)
                        .unwrap_or_else(|| slice_safe_chars(line, 160).to_owned()),
                });
            }
            if guide || production && is_comment(line) {
                let normalized = line.to_ascii_lowercase();
                let literal = term_indices(terms)
                    .filter(|&term| normalized.contains(&query.labels[term]))
                    .fold(0, |mask, term| mask | (1 << term));
                if literal != 0 {
                    pending_comment = Some((index + 1, literal));
                    doc.associate(line, index + 1, literal);
                }
            }
        }
        if !lines.is_empty() {
            doc.hits = query.rank_lines(path, text, path_terms, &lines);
            for hit in &mut doc.hits {
                hit.revision.clone_from(&doc.revision);
            }
        }
        if doc.clue.is_none() && path_terms != 0 {
            doc.clue = Some(Clue {
                line: 0,
                terms: path_terms,
                excerpt: String::new(),
            });
        }
        Some(doc)
    }

    fn count_words(&mut self, query: &Query, text: &str, terms: u64) {
        for word in identifier_words(text) {
            self.length += 1;
            if terms != 0 {
                let matched = if word.is_ascii() {
                    query.words.matches(word)
                } else {
                    query.terms.matches(word)
                };
                for term in matched.iter() {
                    self.counts[term] += 1;
                }
            }
        }
    }

    fn associate(&mut self, line: &str, number: usize, literal: u64) {
        if self.links.len() >= MAX_LINKS_PER_FILE {
            return;
        }
        let tokens = line.split(|c: char| {
            !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '/' | '.' | '\\' | '`')
        });
        for raw in tokens {
            let word = raw.trim_matches(['`', '.', '-', '/', '\\']);
            if !(3..=MAX_KEY_BYTES).contains(&word.len())
                || !word.contains(|c: char| c.is_ascii_alphabetic())
            {
                continue;
            }
            if !(raw.contains('`')
                || word.contains(['_', '-', '/', '.', '\\'])
                || word.bytes().skip(1).any(|ch| ch.is_ascii_uppercase())
                || !line.is_ascii() && word.len() >= 5)
            {
                continue;
            }
            let key = link_key(word);
            if common_entry(&key)
                || matches!(
                    key.as_str(),
                    "function" | "class" | "return" | "const" | "public"
                )
                || self
                    .links
                    .iter()
                    .any(|link| link.key == key && link.line == number)
            {
                continue;
            }
            self.links.push(Association {
                key,
                line: number,
                terms: literal,
            });
            if self.links.len() == MAX_LINKS_PER_FILE {
                break;
            }
        }
    }
}

fn link_key(raw: &str) -> String {
    if raw.contains(['.', '/', '\\']) {
        raw.replace('\\', "/").to_ascii_lowercase()
    } else {
        raw.replace(['_', '-'], "").to_ascii_lowercase()
    }
}

struct Bm25 {
    idf: Vec<f64>,
    average_length: f64,
}

impl Bm25 {
    fn new(docs: &[Document<'_>], term_count: usize) -> Self {
        let mut frequencies = vec![0; term_count];
        let mut length = 0.0;
        for doc in docs {
            length += doc.length as f64;
            for (frequency, &count) in frequencies.iter_mut().zip(&doc.counts) {
                *frequency += usize::from(count != 0);
            }
        }
        let n = docs.len() as f64;
        let idf = frequencies
            .into_iter()
            .map(|df| ((n + 1.0) / (df as f64 + 0.5)).ln())
            .collect();
        Self {
            idf,
            average_length: (length / n.max(1.0)).max(1.0),
        }
    }

    fn score(&self, length: usize, counts: &[u32], scope: u64) -> usize {
        const K1: f64 = 1.2;
        const B: f64 = 0.75;
        let normalization = K1 * (1.0 - B + B * length as f64 / self.average_length);
        let score = term_indices(scope)
            .map(|term| {
                let tf = f64::from(counts[term]);
                self.idf[term] * tf * (K1 + 1.0) / (tf + normalization)
            })
            .sum::<f64>();
        // Keep exact path/identifier and complete-coverage preferences dominant.
        (60.0 * score / (6.0 + score)).round() as usize
    }
}

// Each edge is local to this query and to one line of evidence. Repeated
// occurrences add weight, but disjoint lines never fill each other's gaps.
struct Evidence<'a> {
    path: &'a str,
    line: usize,
    terms: u64,
    count: usize,
}

fn apply_links(context: &Context<'_>, query: &Query, docs: &mut [Document<'_>]) {
    let mut graph: HashMap<String, Evidence<'_>> = HashMap::new();
    for doc in docs.iter() {
        if context.expired() {
            return;
        }
        for link in &doc.links {
            if graph.len() == MAX_LINK_KEYS && !graph.contains_key(&link.key) {
                continue;
            }
            let evidence = graph.entry(link.key.clone()).or_insert(Evidence {
                path: doc.path,
                line: link.line,
                terms: link.terms,
                count: 0,
            });
            evidence.count += 1;
            if link.terms.count_ones() > evidence.terms.count_ones() {
                evidence.path = doc.path;
                evidence.line = link.line;
                evidence.terms = link.terms;
            }
        }
    }
    if graph.is_empty() {
        return;
    }
    let mut linked_comments = HashSet::new();
    for doc in docs.iter_mut() {
        if context.expired() {
            return;
        }
        if Group::for_path(doc.path) != Group::Code {
            continue;
        }
        let path = doc.path.to_ascii_lowercase();
        let path_link = graph
            .get(&path)
            .or_else(|| graph.get(path.rsplit('/').next()?));
        let symbols = doc.declarations.iter().filter_map(|(name, number)| {
            let local = if doc.links.is_empty() {
                None
            } else {
                graph.get(&format!("{}#{name}", doc.path))
            };
            let edge = local.or_else(|| graph.get(&link_key(name)))?;
            Some((name.as_str(), *number, edge))
        });
        let path_terms = query.name_terms(doc.path);
        let Some((name, line, edge, direct)) = symbols
            .chain(path_link.map(|edge| (doc.path, 1, edge)))
            .filter_map(|(name, line, edge)| {
                let direct = path_terms | query.decl_name_terms(name);
                ((direct | edge.terms).count_ones() as usize == query.terms.len())
                    .then_some((name, line, edge, direct))
            })
            .max_by_key(|(_, line, edge, direct)| {
                (direct.count_ones(), edge.count, Reverse(*line))
            })
        else {
            continue;
        };
        let scope = direct | edge.terms;
        let strength = scope.count_ones() as usize * 20 + edge.count.min(4) * 5;
        if let Some(hit) = doc.hits.iter_mut().find(|hit| hit.group == Group::Code) {
            if hit.line == line || name == doc.path {
                hit.score += strength.min(40);
                if scope != direct && !hit.comment && !hit.missing.is_empty() {
                    // A guide can raise a partial match, but cannot prove a call.
                    hit.infer = false;
                    hit.association = format!(" [co-occurrence: {}:{}]", edge.path, edge.line);
                    linked_comments.insert((edge.path, edge.line));
                }
            }
            if scope == direct || !hit.comment || hit.line != edge.line || doc.path != edge.path {
                continue;
            }
            doc.hits.retain(|hit| hit.group != Group::Code);
        } else if scope == direct {
            continue;
        }
        linked_comments.insert((edge.path, edge.line));
        let missing = query
            .labels
            .iter()
            .enumerate()
            .filter(|(i, _)| direct & (1u64 << i) == 0)
            .map(|(_, label)| label.clone())
            .collect();
        doc.hits.push(Hit {
            path: doc.path.into(),
            revision: doc.revision.clone(),
            line,
            group: Group::Code,
            score: strength,
            infer: false,
            comment: false,
            fallback: false,
            missing,
            exact: false,
            scope,
            excerpt: String::new(),
            association: format!("{name} [co-occurrence: {}:{}]", edge.path, edge.line),
        });
    }
    // A source comment used as a bridge should not outrank the declaration
    // it points to. The linked row carries the comment's exact location.
    for doc in docs {
        doc.hits.retain(|hit| {
            hit.group != Group::Code
                || !hit.comment
                || !linked_comments.contains(&(doc.path, hit.line))
        });
    }
}

fn local_clues(query: &Query, docs: &[Document<'_>], model: &Bm25) -> Vec<String> {
    let matched = docs.iter().fold(0, |mask, doc| mask | doc.matched);
    let mut candidates: Vec<_> = docs
        .iter()
        .filter_map(|doc| {
            let clue = doc.clue.as_ref()?;
            let score = model.score(doc.length, &doc.counts, clue.terms);
            Some((doc.path, clue, score))
        })
        .collect();
    candidates.sort_by_key(|(_, clue, score)| Reverse((clue.terms.count_ones(), *score)));
    let mut lines = Vec::new();
    for (path, clue, _) in candidates.iter().take(3) {
        if clue.line == 0 {
            lines.push(format!("{path} (path only)"));
        } else {
            lines.push(format!("{path}:{}  {}", clue.line, clue.excerpt));
        }
    }
    let missing: Vec<_> = query
        .labels
        .iter()
        .enumerate()
        .filter(|(i, _)| matched & (1u64 << i) == 0)
        .map(|(_, label)| label.as_str())
        .collect();
    if missing.is_empty() {
        lines.push("Terms found in separate locations.".into());
    } else {
        lines.push(format!("Unmatched terms: {}", missing.join(", ")));
    }
    let short = candidates
        .first()
        .map(|(_, clue, _)| clue.terms)
        .unwrap_or(0);
    if short == 0 && query.labels.len() > 1 {
        lines.push(format!("Try query: {}", query.labels[0]));
    } else if short == 0 {
        lines.push("Try a symbol name or file path from the module map.".into());
    } else {
        let mut terms: Vec<_> = term_indices(short).collect();
        terms.sort_by(|&a, &b| model.idf[b].total_cmp(&model.idf[a]));
        let words: Vec<_> = terms
            .iter()
            .take(2)
            .map(|&i| query.labels[i].as_str())
            .collect();
        lines.push(format!("Try query: {}", words.join(" ")));
    }
    lines
}

pub(in crate::task_context) struct CachedSource {
    file_id: u32,
    version: u64,
    text: Arc<str>,
    fingerprint: FileFingerprint,
    stamp: FileChangeStamp,
}

// Indexed by position in this query's bounded walk. The catalog can be reordered
// by a later sync, so match graph observations by stable file ID and revision.
pub(in crate::task_context) type BorrowedSources = Vec<Option<CachedSource>>;

pub(in crate::task_context) fn cached_sources(
    context: &Context<'_>,
    files: &[WalkedFile],
) -> BorrowedSources {
    let mut cached = Vec::new();
    // walk_repo_files already supplied the current scope. Only borrow an existing
    // catalog: synchronizing here could trigger a second, unbudgeted cold walk.
    if !FileChangeStamp::has_probe() || context.expired() {
        return cached;
    }
    let Some(repo) = context
        .engine
        .and_then(|engine| engine.get_tracked_repo(context.root))
    else {
        return cached;
    };
    if repo.root() != context.root {
        return cached;
    }
    let state = repo.read_state();
    if state.has_healthy_catalog() {
        cached.resize_with(files.len(), || None);
        for (file, slot) in files.iter().zip(&mut cached) {
            if context.expired() {
                break;
            }
            if let Some(index) = state.path_to_idx.get(&file.rel_path) {
                let indexed = &state.files[*index];
                if let Some(text) = &indexed.text
                    && indexed.abs_path == file.abs_path
                    && indexed.fingerprint.len <= MAX_FILE_BYTES
                    && indexed.stamp != FileChangeStamp::default()
                {
                    *slot = Some(CachedSource {
                        file_id: indexed.id,
                        version: indexed.version,
                        text: Arc::clone(text),
                        fingerprint: indexed.fingerprint,
                        stamp: indexed.stamp,
                    });
                }
            }
        }
    }
    cached
}

pub(in crate::task_context) fn retain_current_sources(
    context: &mut Context<'_>,
    files: &[WalkedFile],
) -> bool {
    let stale: Vec<_> = context
        .borrowed
        .par_iter()
        .zip(files)
        .enumerate()
        .filter_map(|(index, (slot, file))| {
            let source = slot.as_ref()?;
            let current = match context.verified.get(&source.file_id) {
                Some(revision) => *revision == (source.version, source.stamp),
                None => {
                    !context.expired()
                        && FileChangeStamp::probe_regular_file(&file.abs_path)
                            == Some((source.fingerprint, source.stamp))
                }
            };
            (!current).then_some(index)
        })
        .collect();
    for &index in &stale {
        context.borrowed[index] = None;
    }
    stale.is_empty()
}

pub(super) fn search(
    context: &mut Context<'_>,
    files: &[WalkedFile],
    query: &Query,
) -> (Vec<Hit>, Vec<String>) {
    let cached = &context.borrowed;
    #[cfg(test)]
    crate::task_context::profile_tests::mark("lookup", cached.iter().flatten().count());
    let mut docs: Vec<_> = files
        .par_iter()
        .enumerate()
        .filter_map(|(index, file)| {
            if context.expired() {
                return None;
            }
            let text = if let Some(Some(source)) = cached.get(index) {
                Cow::Borrowed(source.text.as_ref())
            } else {
                read_current_text(&file.abs_path, MAX_FILE_BYTES, None)?.0
            };
            Document::collect(context, query, &file.rel_path, &text)
        })
        .collect();
    context.incomplete |= docs.len() < files.len();
    #[cfg(test)]
    crate::task_context::profile_tests::mark("collect", docs.len());
    let model = Bm25::new(&docs, query.terms.len());
    if !context.expired() {
        apply_links(context, query, &mut docs);
    }
    let mut hits = Vec::new();
    for doc in &mut docs {
        for mut hit in doc.hits.drain(..) {
            hit.score += model.score(doc.length, &doc.counts, hit.scope);
            hits.push(hit);
        }
    }
    let clues = if hits.is_empty() {
        local_clues(query, &docs, &model)
    } else {
        Vec::new()
    };
    #[cfg(test)]
    crate::task_context::profile_tests::mark("score", hits.len());
    (hits, clues)
}

//! Offline, snapshot-local term-context vectors. Only implementation paths
//! can rank. Documentation supplies context but cannot request any extra reads.
use super::{Group, InlineTests, retrieval::identifier_words};
use crate::task_context::{MAX_FILE_BYTES, MAX_FILES, is_code_file_for_callers, walk_repo_files};
use crate::workspace_io::read_bounded_text;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

type Sparse = Vec<(usize, f64)>;

struct Document {
    path: String,
    terms: Sparse,
    candidate: bool,
}

#[derive(Default)]
struct Corpus {
    vocabulary: HashMap<String, usize>,
    idf: Vec<f64>,
    docs: Vec<Document>,
}

fn words(text: &str, mut visit: impl FnMut(&str)) {
    for word in identifier_words(text) {
        if word.is_ascii() {
            if word.len() >= 2 && word.contains(|c: char| c.is_ascii_alphabetic()) {
                visit(&word.to_ascii_lowercase());
            }
        } else {
            // Adjacent characters still match inside an unsegmented Chinese sentence.
            let mut start = 0;
            for (offset, ch) in word.char_indices().skip(1) {
                visit(&word[start..offset + ch.len_utf8()]);
                start = offset;
            }
        }
    }
}

fn normalize(weights: &mut Sparse, idf: &[f64]) {
    let mut squared = 0.0;
    for (index, weight) in weights.iter_mut() {
        *weight = (1.0 + weight.ln()) * idf[*index];
        squared += *weight * *weight;
    }
    let length = squared.sqrt();
    for (_, weight) in weights {
        *weight /= length;
    }
}

impl Corpus {
    fn add(&mut self, path: &str, text: &str) {
        let group = Group::for_path(path);
        if group == Group::Test || path.starts_with("tests/") {
            return;
        }
        let mut counts = HashMap::new();
        let mut count = |word: &str| {
            let index = match self.vocabulary.get(word) {
                Some(&index) => index,
                None => {
                    let index = self.idf.len();
                    self.vocabulary.insert(word.to_owned(), index);
                    self.idf.push(0.0);
                    index
                }
            };
            *counts.entry(index).or_insert(0.0) += 1.0;
        };
        words(path, &mut count);
        let mut tests = InlineTests::default();
        for line in text.lines() {
            if !path.ends_with(".rs") || !tests.observe(line) {
                words(line, &mut count);
            }
        }
        let mut terms: Sparse = counts.into_iter().collect();
        terms.sort_unstable_by_key(|&(index, _)| index);
        for &(index, _) in &terms {
            self.idf[index] += 1.0;
        }
        self.docs.push(Document {
            path: path.to_owned(),
            terms,
            candidate: group == Group::Code,
        });
    }

    fn finish(&mut self) {
        for frequency in &mut self.idf {
            *frequency = ((self.docs.len() as f64 + 1.0) / (*frequency + 1.0)).ln() + 1.0;
        }
        for doc in &mut self.docs {
            normalize(&mut doc.terms, &self.idf);
        }
    }

    fn project(&self, vector: &[f64]) -> Vec<f64> {
        self.docs
            .iter()
            .map(|doc| doc.terms.iter().map(|&(i, w)| vector[i] * w).sum())
            .collect()
    }

    fn search(&self, query: &str) -> (Vec<&str>, Vec<&str>) {
        let mut terms = vec![0.0; self.vocabulary.len()];
        words(query, |word| {
            if let Some(&index) = self.vocabulary.get(word) {
                terms[index] += self.idf[index];
            }
        });
        // D has unit-length TF-IDF rows. Dq is the direct control. Projecting
        // back via Dᵀ lets terms sharing a document carry evidence to other files.
        let direct = self.project(&terms);
        terms.fill(0.0);
        for (doc, &score) in self.docs.iter().zip(&direct) {
            if score > 0.0 {
                for &(index, weight) in &doc.terms {
                    terms[index] += weight * score;
                }
            }
        }
        let related = self.project(&terms);
        (self.top(&direct), self.top(&related))
    }

    fn top(&self, scores: &[f64]) -> Vec<&str> {
        let mut ranked: Vec<_> = self
            .docs
            .iter()
            .zip(scores)
            .filter(|(doc, score)| doc.candidate && **score > 0.0)
            .collect();
        ranked.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.path.cmp(&b.path)));
        ranked
            .iter()
            .take(3)
            .map(|(doc, _)| doc.path.as_str())
            .collect()
    }
}

pub(in crate::task_context) fn compare(root: &Path, query: &str) {
    let start = Instant::now();
    let files = walk_repo_files(
        root,
        root,
        MAX_FILES,
        start + Duration::from_secs(30),
        |path, rel| is_code_file_for_callers(path) || super::is_document(rel),
    );
    assert!(!files.truncated, "incomplete semantic corpus");
    let mut corpus = Corpus::default();
    for file in files.files {
        let source = read_bounded_text(&file.abs_path, MAX_FILE_BYTES)
            .unwrap_or_else(|| panic!("unreadable semantic document: {}", file.rel_path));
        corpus.add(&file.rel_path, &source);
    }
    corpus.finish();
    let built = Instant::now();
    let (direct, related) = corpus.search(query);
    let query_ns = built.elapsed().as_nanos();
    let result = json!({
        "buildNs": (built - start).as_nanos(), "queryNs": query_ns,
        "documents": corpus.docs.len(), "terms": corpus.vocabulary.len(),
        "direct": direct, "related": related,
    });
    println!("AGYRS_LOCAL {result}");
}

#[test]
fn local_context_bridges_disjoint_terms_without_test_or_dictionary_leakage() {
    let mut corpus = Corpus::default();
    corpus.add("README.md", "出账结算 settleInvoices");
    corpus.add("tests/billing.rs", "出账结算 decoy");
    corpus.add("tests/README.md", "出账结算 decoy");
    corpus.add("billing.rs", "fn settle_invoices() {}");
    corpus.add(
        "noise.rs",
        "fn decoy() {}\n#[cfg(test)]\nmod tests {\n    // 出账结算\n}",
    );
    corpus.finish();
    let (direct, related) = corpus.search("结算");
    assert!(direct.is_empty());
    assert_eq!(related, ["billing.rs"]);
    assert_eq!(corpus.search("unseen"), (vec![], vec![]));
}

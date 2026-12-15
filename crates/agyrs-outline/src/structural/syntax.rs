//! Share validation (including broken syntax) between all patterns for one snapshot.
//! Neither a cancelled parser nor a query-specific matching error is a syntax verdict.
use super::{CANCELLED, MAX_AST_ANALYSIS_BYTES, parse_source};
use agyrs_core::lang::FileLang;
use agyrs_core::structural::{CancellationToken, StructuralSource, structural_cache_budget};
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;
use tree_sitter::Tree;

const SYNTAX_ERROR: &str = "AST source syntax error; refusing partial matches";
const INVALID_SOURCE: &str = "AST source must fit 2 MiB and contain no NUL";

// Reserve half for verdicts (including allocation overhead), half for trees.
// At the default ceiling this admits 65,536 verdicts and 16 MiB of trees.
static CACHE_BYTES: LazyLock<usize> = LazyLock::new(structural_cache_budget);

#[derive(PartialEq, Eq)]
enum Version {
    Stamped(FileFingerprint, FileChangeStamp),
    Content([u8; 32]),
}

#[derive(Default)]
enum Verdict {
    #[default]
    Unknown,
    Invalid(&'static str),
    Valid(Weak<Tree>),
}

struct Entry {
    language: FileLang,
    version: Version,
    verdict: Arc<Mutex<Verdict>>,
}

// Bound validity records independently of the much larger syntax trees. The
// change stamp includes volume and file identity. A bucket hash only selects
// the lock: matching always checks the full version and grammar.
fn entry(language: FileLang, source: &StructuralSource<'_>) -> Arc<Mutex<Verdict>> {
    const PER_BUCKET: usize = 32;
    static BUCKETS: LazyLock<Vec<Mutex<VecDeque<Entry>>>> = LazyLock::new(|| {
        let buckets = *CACHE_BYTES / 2 / 256 / PER_BUCKET;
        (0..buckets).map(|_| Mutex::new(VecDeque::new())).collect()
    });
    let mut hasher = DefaultHasher::new();
    language.hash(&mut hasher);
    let version = match source.version {
        Some((fingerprint, stamp)) if stamp != FileChangeStamp::default() => {
            source.path.hash(&mut hasher);
            Version::Stamped(fingerprint, stamp)
        }
        _ => {
            let hash = source.digest();
            hash.hash(&mut hasher);
            Version::Content(hash)
        }
    };
    let mut bucket = BUCKETS[hasher.finish() as usize % BUCKETS.len()].lock();
    if let Some(existing) = bucket
        .iter()
        .find(|e| e.language == language && e.version == version)
    {
        return Arc::clone(&existing.verdict);
    }
    if bucket.len() == PER_BUCKET {
        bucket.pop_back();
    }
    let verdict = Arc::default();
    bucket.push_front(Entry {
        language,
        version,
        verdict: Arc::clone(&verdict),
    });
    verdict
}

struct Trees {
    entries: VecDeque<(Arc<Tree>, usize)>,
    bytes: usize,
}

impl Trees {
    const fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
        }
    }

    fn retain(&mut self, tree: &Arc<Tree>, cost: usize, limit: usize) {
        if cost > limit {
            return;
        }
        while self.bytes + cost > limit {
            if let Some((_, previous)) = self.entries.pop_front() {
                self.bytes -= previous;
            }
        }
        self.entries.push_back((Arc::clone(tree), cost));
        self.bytes += cost;
    }
}

// A sweep of literal misses must not displace all trees used for matching.
// Tree-sitter exposes node counts, not heap sizes. Charge conservatively and
// keep only a weak reference in each verdict, even after content eviction.
fn remember(tree: &Arc<Tree>, len: usize, validate_only: bool) {
    static MATCHES: Mutex<Trees> = Mutex::new(Trees::new());
    static MISSES: Mutex<Trees> = Mutex::new(Trees::new());
    let cost = 512 + len + 128 * tree.root_node().descendant_count();
    let miss_limit = *CACHE_BYTES / 8;
    if validate_only {
        MISSES.lock().retain(tree, cost, miss_limit);
    } else {
        MATCHES.lock().retain(tree, cost, 3 * miss_limit);
    }
}

pub(super) fn validated_tree(
    language: FileLang,
    source: &StructuralSource<'_>,
    validate_only: bool,
    cancel: &CancellationToken,
) -> Result<Option<Arc<Tree>>, String> {
    let slot = entry(language, source);
    // Contention is per immutable version. Never hold the bucket or repo lock
    // during a parse, and let waiting queries cancel independently.
    let mut verdict = loop {
        if cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        if let Some(guard) = slot.try_lock_for(Duration::from_millis(5)) {
            break guard;
        }
    };
    match &*verdict {
        Verdict::Invalid(reason) => return Err((*reason).into()),
        Verdict::Valid(_) if validate_only => return Ok(None),
        Verdict::Valid(tree) => {
            if let Some(tree) = tree.upgrade() {
                source.retain_parse(&tree);
                return Ok(Some(tree));
            }
        }
        Verdict::Unknown => {}
    }
    let text = source.text();
    if text.len() > MAX_AST_ANALYSIS_BYTES || text.contains('\0') {
        *verdict = Verdict::Invalid(INVALID_SOURCE);
        return Err(INVALID_SOURCE.into());
    }
    let tree = parse_source(language, text, cancel)?;
    if tree.root_node().has_error() {
        *verdict = Verdict::Invalid(SYNTAX_ERROR);
        return Err(SYNTAX_ERROR.into());
    }
    let tree = Arc::new(tree);
    source.retain_parse(&tree);
    *verdict = Verdict::Valid(Arc::downgrade(&tree));
    drop(verdict);
    remember(&tree, text.len(), validate_only);
    Ok((!validate_only).then_some(tree))
}

//! Cold single-root scans can reuse syntax by content. Reuse resolved edges
//! only after rebuilding project bindings and checking the ordered declarations.
use super::{Bindings, CallFunction, Edge, Graph, ParsedFile, RepoHandle, links};
use agyrs_core::ImportedModule;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

type Syntax = (Vec<CallFunction>, bool, Vec<ImportedModule>);
type SavedFiles = HashMap<String, (String, Option<Syntax>)>;

#[derive(Serialize, Deserialize)]
struct Snapshot<F, B, L> {
    root: String,
    abi: String,
    files: F,
    sources: B,
    links: L,
}

type Stored = Snapshot<SavedFiles, Vec<(String, Bindings)>, Vec<(Vec<Edge>, Vec<String>)>>;

pub(super) struct Session {
    deadline: Instant,
    abi: &'static str,
    saved: Mutex<SavedFiles>,
    current: HashMap<String, Arc<ParsedFile>>,
    previous: Option<Stored>,
}

impl Session {
    pub(super) fn open(repo: &RepoHandle, abi: &'static str, deadline: Instant) -> Option<Self> {
        if cfg!(test) && std::env::var_os("AGYRS_TEST_TRACE_CHILD").is_none() {
            return None;
        }
        if repo
            .dep_graph_extension(links::LinkCache::default)
            .has_root()
            || !repo.trace_cache_enabled()
        {
            return None;
        }
        let root = repo.root().to_str()?;
        let mut previous = repo
            .load_trace_cache()
            .and_then(|bytes| serde_json::from_slice::<Stored>(&bytes).ok())
            .filter(|snapshot| snapshot.root == root && snapshot.abi == abi);
        let saved = previous
            .as_mut()
            .map(|snapshot| std::mem::take(&mut snapshot.files))
            .unwrap_or_default();
        Some(Self {
            deadline,
            abi,
            saved: Mutex::new(saved),
            current: HashMap::new(),
            previous,
        })
    }

    pub(super) fn take(&self, path: &str, digest: &str) -> Option<Syntax> {
        let mut files = self.saved.lock();
        let (saved, syntax) = files.get_mut(path)?;
        if saved != digest {
            return None;
        }
        syntax.take()
    }

    pub(super) fn record(&mut self, path: &str, parsed: Arc<ParsedFile>) {
        self.current.insert(path.to_owned(), parsed);
    }

    pub(super) fn restore(&self, graph: &mut Graph) -> bool {
        let Some(snapshot) = &self.previous else {
            return false;
        };
        // Compare the prefix actually consumed, including the file at the
        // entry cutoff. Speculatively parsed files are not graph inputs.
        let files = self.saved.lock();
        if files.len() != self.current.len()
            || self.current.iter().any(|(path, parsed)| {
                files
                    .get(path)
                    .is_none_or(|(digest, _)| digest != &parsed.digest)
            })
            || snapshot.sources.len() != graph.sources.len()
            || snapshot.links.len() != graph.functions.len()
        {
            return false;
        }
        // A changed manifest or reexport can retarget unchanged calls.
        for ((path, bindings), source) in snapshot.sources.iter().zip(&graph.sources) {
            if path != &source.relative || bindings != source.bindings.as_ref() {
                return false;
            }
        }
        for (edges, issues) in &snapshot.links {
            if edges
                .iter()
                .any(|edge| edge.target >= graph.functions.len() || edge.line == 0)
                || issues.iter().any(|issue| known_issue(issue).is_none())
            {
                return false;
            }
        }
        for ((edges, issues), function) in snapshot.links.iter().zip(&mut graph.functions) {
            function.outgoing.clone_from(edges);
            function
                .issues
                .extend(issues.iter().filter_map(|issue| known_issue(issue)));
        }
        true
    }

    pub(super) fn publish(
        &self,
        repo: &RepoHandle,
        graph: &Graph,
        check: &impl Fn() -> Result<(), String>,
    ) {
        // Leave time for the caller's remaining analysis and rendering.
        let can_save = || {
            check().is_ok()
                && self.deadline.saturating_duration_since(Instant::now())
                    > Duration::from_millis(250)
        };
        if graph.functions.is_empty() || !can_save() {
            return;
        }
        let snapshot = Snapshot {
            root: repo.root().to_string_lossy().into_owned(),
            abi: self.abi.to_owned(),
            files: self
                .current
                .iter()
                .map(|(path, parsed)| {
                    (
                        path,
                        (
                            &parsed.digest,
                            (&*parsed.functions, parsed.partial, &parsed.imports),
                        ),
                    )
                })
                .collect::<HashMap<_, _>>(),
            sources: graph
                .sources
                .iter()
                .map(|s| (&s.relative, &*s.bindings))
                .collect::<Vec<_>>(),
            links: graph
                .functions
                .iter()
                .map(|f| (&f.outgoing, &f.issues))
                .collect::<Vec<_>>(),
        };
        let mut payload = BoundedPayload {
            bytes: Vec::new(),
            can_save: &can_save,
        };
        if serde_json::to_writer(&mut payload, &snapshot).is_ok() && can_save() {
            repo.save_trace_cache(&payload.bytes);
        }
    }
}

// Only restore the static diagnostics emitted by resolve_calls.
fn known_issue(issue: &str) -> Option<&'static str> {
    [
        links::UNRESOLVED,
        "implicit receiver may dispatch dynamically",
        "macro calls not expanded",
        "dynamic dispatch not resolved statically",
        "ambiguous calls skipped",
    ]
    .into_iter()
    .find(|&known| known == issue)
}

struct BoundedPayload<'a> {
    bytes: Vec<u8>,
    can_save: &'a dyn Fn() -> bool,
}

impl Write for BoundedPayload<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let len = self.bytes.len();
        if bytes.len() > RepoHandle::MAX_TRACE_CACHE_BYTES - len {
            return Err(std::io::Error::other("trace snapshot too large"));
        }
        if len >> 16 != (len + bytes.len()) >> 16 && !(self.can_save)() {
            return Err(std::io::Error::other("trace snapshot cancelled"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

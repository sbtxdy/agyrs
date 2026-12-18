mod ast_analysis;
mod audit_regressions;
mod dir_and_kinds;
mod fallback_and_spill;
mod lightweight;
mod outline_enhancements;
mod path_suggestions;
mod preview;
mod proptest_invariants;
mod read_slices;
mod rich_filter_and_fields;
mod tool_and_render;
mod ts_symbols;
mod windows;

use crate::TreeSitterAstAnalyzer;
use agyrs_core::{AstAnalyzer, OutlineSymbol};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

pub(super) fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => thread::park(),
        }
    }
}

pub(super) struct TempWorkspace {
    pub dir: PathBuf,
}

impl TempWorkspace {
    pub(super) fn new(prefix: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agyrs-outline-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        Self { dir }
    }

    pub(super) fn write(&self, rel: &str, content: &str) {
        let full = self.dir.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(full, content).expect("write test file");
    }

    pub(super) fn write_bytes(&self, rel: &str, bytes: &[u8]) {
        let full = self.dir.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(full, bytes).expect("write test bytes");
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn extract(path: &str, src: &str) -> Vec<OutlineSymbol> {
    let lines: Vec<&str> = src.split('\n').collect();
    TreeSitterAstAnalyzer.extract_symbols(Path::new(path), &lines)
}

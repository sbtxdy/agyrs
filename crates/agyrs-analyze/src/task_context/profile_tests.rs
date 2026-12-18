//! Runs in an isolated libtest process, selected by tests/phase1-history.mjs.
//! Only the coordinator records wall time. Summing parallel reads overcounts it.
//! Walk includes grammar detection. Lookup counts eligible cached sources before
//! fingerprint checks. Collect includes reads and line ranking. Score counts hits
//! before filtering, rerank counts all groups before the three-code-hit cutoff.
//! Evidence excludes caller inference and check suggestions. Finish includes
//! rendering and returning from Rayon, with transport measured separately by MCP.
use agyrs_core::{ToolRuntimeConfig, workspace::WorkspaceEngine};
use agyrs_outline::TreeSitterAstAnalyzer;
use parking_lot::Mutex;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

// The coordinator moves from Tokio to Rayon. Only the explicitly selected
// ignored test installs a recorder, and the runner starts one process per case.
type Sample = (&'static str, Instant, usize);
static SAMPLES: OnceLock<Mutex<Vec<Sample>>> = OnceLock::new();

pub(super) fn mark(stage: &'static str, count: usize) {
    if let Some(samples) = SAMPLES.get() {
        samples.lock().push((stage, Instant::now(), count));
    }
}

#[tokio::test]
#[ignore = "run node tests/phase1-history.mjs --diagnostics"]
async fn profile_query() {
    let root = std::env::current_dir().unwrap();
    let query = std::env::var("AGYRS_TEST_QUERY").expect("history replay query");
    let config =
        ToolRuntimeConfig::default().with_workspace_engine(Some(WorkspaceEngine::global()));
    let samples = SAMPLES.get_or_init(|| Mutex::new(Vec::with_capacity(12)));
    for temperature in ["cold", "warm"] {
        let args = json!({ "query": query });
        let start = Instant::now();
        let output = super::run(args, &root, config, Arc::new(TreeSitterAstAnalyzer)).await;
        mark("finish", 0);
        assert!(!output.is_error, "{}", output.text);
        let mut previous = start;
        let mut stages = BTreeMap::new();
        let mut counts = BTreeMap::new();
        for (stage, end, count) in samples.lock().drain(..) {
            *stages.entry(stage).or_insert(0) += (end - previous).as_nanos();
            if matches!(stage, "walk" | "lookup" | "collect" | "score" | "rerank") {
                counts.insert(stage, count);
            }
            previous = end;
        }
        let report = json!({
            "temperature": temperature, "stagesNs": stages, "counts": counts,
            "totalNs": (previous - start).as_nanos(), "text": output.text,
            "coverage": output.structured_content,
        });
        println!("AGYRS_PROFILE {report}");
    }
    super::rank::semantic_tests::compare(&root, &query);
}

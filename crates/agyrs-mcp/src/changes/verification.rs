use agyrs_analyze::WorktreeEvidence;
use agyrs_core::rev::sha256_hex;
use agyrs_edits::CheckpointEvidence;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Identity {
    pub root: PathBuf,
    pub session_key: String,
    pub checkpoint: String,
    pub snapshot: String,
}

impl Identity {
    pub fn bind(
        journal: &CheckpointEvidence,
        target: &str,
        current: &WorktreeEvidence,
    ) -> Option<Self> {
        let checkpoint = (
            target,
            journal.anchor,
            journal.timestamp?,
            sha256_hex(journal.baseline.as_deref()?),
        );
        let snapshot = (current.head.as_ref()?, &current.files);
        Some(Self {
            root: journal.root.clone(),
            session_key: journal.session_key.clone(),
            checkpoint: sha256_hex(&serde_json::to_vec(&checkpoint).ok()?),
            snapshot: sha256_hex(&serde_json::to_vec(&snapshot).ok()?),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TestEvidence {
    Ran,
    Zero,
    NotRun,
    Unknown,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Summary {
    pub verify: String,
    pub new: u64,
    pub resolved: u64,
    pub existing: u64,
    pub tests: TestEvidence,
    pub complete: bool,
}

pub(super) trait DeltaSource {
    fn lookup(&self, expected: &Identity) -> Option<(Identity, Summary)>;
}

pub(super) struct Recorded<'a> {
    pub journal: &'a CheckpointEvidence,
    pub target: &'a str,
    pub current: &'a WorktreeEvidence,
}

impl DeltaSource for Recorded<'_> {
    fn lookup(&self, _: &Identity) -> Option<(Identity, Summary)> {
        let record = self.journal.verification.as_ref()?;
        let before: WorktreeEvidence =
            serde_json::from_slice(self.journal.baseline.as_deref()?).ok()?;
        let summary =
            record.matching_summary(&self.journal.root, &before.files, &self.current.files)?;
        Some((
            Identity::bind(self.journal, self.target, self.current)?,
            serde_json::from_value(serde_json::to_value(summary).ok()?).ok()?,
        ))
    }
}

pub(super) fn lookup(source: Option<&dyn DeltaSource>, expected: Option<&Identity>) -> Value {
    if let (Some(source), Some(expected)) = (source, expected)
        && let Some((observed, summary)) = source.lookup(expected)
        && observed == *expected
    {
        return json!(summary);
    }
    json!("unavailable")
}

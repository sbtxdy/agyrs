use agyrs_core::ToolOutput;
use std::fs::Permissions;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditEffects {
    None,
    Applied,
    Partial,
    Unknown,
}

impl EditEffects {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Applied => "applied",
            Self::Partial => "partial",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) const fn text_tag(self) -> &'static str {
        match self {
            Self::None => "[effects: none]",
            Self::Applied => "[effects: applied — edits committed; do NOT re-apply, fix forward]",
            Self::Partial => "[effects: partial]",
            Self::Unknown => "[effects: unknown — inspect disk state before retrying]",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerifyStatus {
    NotRun,
    Skipped,
    Running,
    Passed,
    Failed,
    TimedOut,
}

impl VerifyStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::NotRun => "not_run",
            Self::Skipped => "skipped",
            Self::Running => "running",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
        }
    }
}

/// Add stable machine-readable edit state alongside the human-readable receipt.
/// Preserve other fields such as a retained verification log or lock-owner details.
pub(crate) fn with_edit_state(
    mut output: ToolOutput,
    effects: EditEffects,
    verify_status: VerifyStatus,
) -> ToolOutput {
    let data = output
        .structured_content
        .get_or_insert_with(|| serde_json::json!({}));
    data["effects"] = effects.as_str().into();
    data["verify_status"] = verify_status.as_str().into();
    output
}

pub const MAX_EDITS_PER_CALL: usize = 100;
pub(crate) const EXAMPLE_APPLY_EDITS: &str = r#"{"cwd":"C:\\path\\to\\repo","edits":[{"path":"src/index.ts","hunks":[{"target":"old","replacement":"new"}]}]}"#;

pub(crate) const MAX_EDIT_FILE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertMode {
    Before,
    After,
}

impl InsertMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

/// One contiguous modified run within a parsed patch hunk.
#[derive(Debug, Clone)]
pub(crate) struct PatchChange {
    pub(crate) old_bytes: std::ops::Range<usize>,
    pub(crate) new_bytes: std::ops::Range<usize>,
    pub(crate) old_lines: std::ops::Range<usize>,
}

/// Verified coordinates from a parsed unified diff. Context lines anchor the match
/// but are excluded from the byte ranges written to disk.
#[derive(Debug, Clone)]
pub(crate) struct PatchAnchor {
    pub(crate) old_start: Option<usize>,
    /// Context anchor lines from `@@ <anchor>` / `@@ @@ <anchor>` headers (trimmed, non-empty).
    pub(crate) context_anchors: Vec<String>,
    /// True for Codex-style `@@ <anchor>` headers where anchors must resolve explicitly.
    /// False for `@@ @@ <note>` headers where an unmatched trailing note falls back on unique hunks.
    pub(crate) anchors_required: bool,
    pub(crate) changes: Vec<PatchChange>,
}

#[derive(Debug, Clone, Default)]
pub struct EditHunk {
    /// Parsed unified-diff anchor and changed-run coordinates.
    pub(crate) patch_anchor: Option<PatchAnchor>,
    pub target: String,
    pub replacement: String,
    pub symbol: Option<String>,
    pub end_target: Option<String>,
    pub insert: Option<InsertMode>,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub replace_all: bool,
    pub ignore_indentation: bool,
    pub regex: bool,
    pub regex_flags: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyShell {
    Bash,
    Pwsh,
    Python,
}

#[derive(Debug, Clone)]
pub struct VerifySpec {
    pub shell: Option<VerifyShell>,
    pub foreground_wait_ms: Option<u64>,
    pub command: String,
    pub cwd: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyntaxCheckMode {
    Off,
    #[default]
    Warn,
    Strict,
}

impl FromStr for SyntaxCheckMode {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "warn" => Ok(Self::Warn),
            "strict" => Ok(Self::Strict),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SymbolEditKind {
    Replace,
    Insert(InsertMode),
}

#[derive(Debug, Clone)]
pub(crate) struct SymbolEditOp {
    pub(crate) symbol: String,
    pub(crate) kind: SymbolEditKind,
    pub(crate) replacement: String,
}

#[derive(Debug, Clone, Default)]
pub struct FileEditInput {
    pub path: String,
    pub expected_rev: Option<String>,
    pub patch: Option<String>,
    pub ignore_indentation: bool,
    pub hunks: Vec<EditHunk>,
    pub create: Option<String>,
    pub overwrite: bool,
    pub delete: bool,
    pub rename_to: Option<String>,
    pub replace_symbol: Option<String>,
    pub insert_symbol: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ApplyEditsRequest {
    pub edits: Vec<FileEditInput>,
    pub dry_run: bool,
    pub best_effort: bool,
    pub show_diff: bool,
    pub format: bool,
    pub syntax_check: SyntaxCheckMode,
    pub rollback_on_verify_fail: bool,
    pub strict_rev: bool,
    pub verify: Option<VerifySpec>,
    pub verify_timeout_ms: Option<u64>,
    pub max_verify_chars: Option<usize>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedBatch {
    pub(crate) dry_run: bool,
    pub(crate) best_effort: bool,
    pub(crate) show_diff: bool,
    pub(crate) format: bool,
    pub(crate) syntax_check: SyntaxCheckMode,
    pub(crate) rollback_on_verify_fail: bool,
    pub(crate) strict_rev: bool,
    pub(crate) verify: Option<VerifySpec>,
    pub(crate) verify_timeout_ms: u64,
    pub(crate) max_verify_chars: usize,
    pub(crate) session_id: Option<String>,
    pub(crate) writable_roots: Vec<(PathBuf, PathBuf)>,
    pub(crate) norm_base: PathBuf,
    pub(crate) canon_base: PathBuf,
    pub(crate) read_only_dirs: Vec<(PathBuf, PathBuf)>,
    pub(crate) all_entries: Vec<MergedEditEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct MergedEditEntry {
    pub(crate) request_indices: Vec<usize>,
    pub(crate) expected_rev: Option<String>,
    pub(crate) abs_path: PathBuf,
    pub(crate) write_target_path: PathBuf,
    pub(crate) rel_path: String,
    pub(crate) create: Option<String>,
    pub(crate) overwrite: bool,
    pub(crate) delete: bool,
    pub(crate) rename_to_abs: Option<PathBuf>,
    pub(crate) rename_target_path: Option<PathBuf>,
    pub(crate) rename_rel_path: Option<String>,
    pub(crate) hunks: Vec<EditHunk>,
    pub(crate) symbol_ops: Vec<SymbolEditOp>,
}

impl MergedEditEntry {
    pub(crate) fn has_text_edits(&self) -> bool {
        !self.hunks.is_empty() || !self.symbol_ops.is_empty()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MatchSpan {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) replacement: String,
    pub(crate) hunk_index: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct CasMetadata {
    pub(crate) len: u64,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) captured_at: SystemTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanKind {
    Write,
    Delete,
    Rename,
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedWrite {
    pub(crate) request_indices: Vec<usize>,
    pub(crate) kind: PlanKind,
    pub(crate) write_target_path: PathBuf,
    pub(crate) rel_path: String,
    pub(crate) rename_target_path: Option<PathBuf>,
    pub(crate) rename_rel_path: Option<String>,
    pub(crate) is_case_only_rename: bool,
    pub(crate) existed: bool,
    pub(crate) original_bytes: Option<Vec<u8>>,
    pub(crate) original_meta: Option<CasMetadata>,
    pub(crate) original_symlink_target: Option<PathBuf>,
    pub(crate) dest_existed: bool,
    pub(crate) dest_was_vacated_in_batch: bool,
    pub(crate) dest_original_path: Option<PathBuf>,
    pub(crate) dest_original_bytes: Option<Vec<u8>>,
    pub(crate) dest_original_meta: Option<CasMetadata>,
    pub(crate) dest_original_symlink_target: Option<PathBuf>,
    pub(crate) new_bytes: Vec<u8>,
    /// File entry to restore if a checkpoint captured a symbolic link.
    pub(crate) restore_link: Option<PathBuf>,
    pub(crate) restore_permissions: Option<Permissions>,
    pub(crate) hunk_count: usize,
    pub(crate) line_delta: isize,
    pub(crate) created: bool,
    pub(crate) replace_symlink_entry: bool,
    pub(crate) is_no_op: bool,
    pub(crate) match_notes: Vec<String>,
    pub(crate) diff_old_text: Option<String>,
    pub(crate) diff_new_text: Option<String>,
}

impl MergedEditEntry {
    pub(crate) fn new_plan(&self, kind: PlanKind, path: PathBuf) -> PlannedWrite {
        let mut plan = PlannedWrite::new(kind, path, self.rel_path.clone());
        plan.request_indices.clone_from(&self.request_indices);
        plan
    }
}

impl PlannedWrite {
    pub(crate) fn new(kind: PlanKind, write_target_path: PathBuf, rel_path: String) -> Self {
        Self {
            request_indices: Vec::new(),
            kind,
            write_target_path,
            rel_path,
            rename_target_path: None,
            rename_rel_path: None,
            is_case_only_rename: false,
            existed: true,
            original_bytes: None,
            original_meta: None,
            original_symlink_target: None,
            dest_existed: false,
            dest_was_vacated_in_batch: false,
            dest_original_path: None,
            dest_original_bytes: None,
            dest_original_meta: None,
            dest_original_symlink_target: None,
            new_bytes: Vec::new(),
            restore_link: None,
            restore_permissions: None,
            hunk_count: 0,
            line_delta: 0,
            created: false,
            replace_symlink_entry: false,
            is_no_op: false,
            match_notes: Vec::new(),
            diff_old_text: None,
            diff_new_text: None,
        }
    }
}

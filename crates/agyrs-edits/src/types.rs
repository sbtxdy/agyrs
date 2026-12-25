use agyrs_core::ToolOutput;
use agyrs_core::workspace::FileChangeStamp;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditEffects {
    #[default]
    None,
    Applied,
    Partial,
    Unknown,
}

/// Describes the disk mutation produced by an edit transaction.
///
/// This is an internal cross-crate result.  Protocol adapters should derive their
/// user-facing receipt from this value instead of inferring paths from request JSON
/// or serialized output.  `possible_dirty_paths` is deliberately conservative when
/// a cancellation or rollback failure means that the exact disk state is unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MutationSet {
    pub changed_paths: Vec<PathBuf>,
    pub created_paths: Vec<PathBuf>,
    pub deleted_paths: Vec<PathBuf>,
    pub renamed_paths: Vec<(PathBuf, PathBuf)>,
    pub possible_dirty_paths: Vec<PathBuf>,
    pub affected_roots: Vec<PathBuf>,
    pub applied_edit_indices: Vec<usize>,
    pub effects: EditEffects,
    pub rollback: RollbackState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RollbackState {
    #[default]
    NotRun,
    Completed,
    Incomplete,
    Unknown,
}

impl MutationSet {
    pub(crate) fn from_plans(
        plans: &[PlannedWrite],
        writable_roots: &[(PathBuf, PathBuf)],
        default_root: &Path,
        effects: EditEffects,
        rollback: RollbackState,
    ) -> Self {
        let mut set = Self {
            effects,
            rollback,
            ..Self::default()
        };
        for plan in plans.iter().filter(|plan| !plan.is_no_op) {
            set.applied_edit_indices
                .extend(plan.request_indices.iter().copied());
            set.changed_paths.push(plan.write_target_path.clone());
            match &plan.op {
                PlanOp::Write { created: true } => {
                    set.created_paths.push(plan.write_target_path.clone());
                }
                PlanOp::Write { created: false } => {}
                PlanOp::Delete => {
                    set.deleted_paths.push(plan.write_target_path.clone());
                }
                PlanOp::CaseOnlyRename { target_path, .. } => {
                    set.renamed_paths
                        .push((plan.write_target_path.clone(), target_path.clone()));
                    set.changed_paths.push(target_path.clone());
                }
                PlanOp::MoveRename(dest) => {
                    set.renamed_paths
                        .push((plan.write_target_path.clone(), dest.target_path.clone()));
                    set.changed_paths.push(dest.target_path.clone());
                    if matches!(
                        &dest.snapshot,
                        DiskSnapshot::Absent | DiskSnapshot::VacatedInBatch
                    ) {
                        set.created_paths.push(dest.target_path.clone());
                    }
                }
            }
        }
        set.applied_edit_indices.sort_unstable();
        set.applied_edit_indices.dedup();
        set.changed_paths = dedup_paths(set.changed_paths);
        set.created_paths = dedup_paths(set.created_paths);
        set.deleted_paths = dedup_paths(set.deleted_paths);
        set.affected_roots = affected_roots(
            set.changed_paths
                .iter()
                .chain(set.created_paths.iter())
                .chain(set.deleted_paths.iter())
                .chain(set.renamed_paths.iter().flat_map(|(from, to)| [from, to])),
            writable_roots,
            default_root,
        );
        if matches!(effects, EditEffects::Unknown)
            || matches!(rollback, RollbackState::Incomplete | RollbackState::Unknown)
        {
            set.possible_dirty_paths = set.changed_paths.clone();
            for (from, to) in &set.renamed_paths {
                set.possible_dirty_paths.push(from.clone());
                set.possible_dirty_paths.push(to.clone());
            }
            set.possible_dirty_paths = dedup_paths(std::mem::take(&mut set.possible_dirty_paths));
        }
        set
    }

    pub(crate) fn for_paths(
        paths: impl IntoIterator<Item = PathBuf>,
        writable_roots: &[(PathBuf, PathBuf)],
        default_root: &Path,
        effects: EditEffects,
        rollback: RollbackState,
    ) -> Self {
        let changed_paths = dedup_paths(paths.into_iter().collect());
        let affected_roots = affected_roots(changed_paths.iter(), writable_roots, default_root);
        let possible_dirty_paths = if matches!(effects, EditEffects::Unknown)
            || matches!(rollback, RollbackState::Incomplete | RollbackState::Unknown)
        {
            changed_paths.clone()
        } else {
            Vec::new()
        };
        Self {
            changed_paths,
            possible_dirty_paths,
            affected_roots,
            effects,
            rollback,
            ..Self::default()
        }
    }
}

fn dedup_paths(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths.dedup();
    paths
}

fn affected_roots<'a>(
    paths: impl IntoIterator<Item = &'a PathBuf>,
    writable_roots: &[(PathBuf, PathBuf)],
    default_root: &Path,
) -> Vec<PathBuf> {
    use agyrs_core::paths::rel_posix_under;

    // Checkpoints have one owner, but each containing workspace can have its own LSP.
    let mut roots = std::collections::BTreeSet::new();
    for path in paths {
        let contains =
            |root: &Path| path.starts_with(root) || rel_posix_under(root, path).is_some();
        let mut matched = false;
        for (norm, canon) in writable_roots {
            if contains(norm) || (norm != canon && contains(canon)) {
                roots.insert(canon.as_path());
                matched = true;
            }
        }
        if !matched {
            roots.insert(default_root);
        }
    }
    roots.into_iter().map(Path::to_owned).collect()
}

#[cfg(test)]
mod mutation_set_tests {
    use super::*;

    #[test]
    fn collects_write_delete_rename_and_roots() {
        let root = PathBuf::from("C:/repo");
        let extra = PathBuf::from("C:/repo/child");
        let mut write = PlannedWrite::new_write(root.join("a.txt"), "a.txt".into(), true);
        write.request_indices = vec![2];
        let mut delete = PlannedWrite::new_delete(root.join("gone.txt"), "gone.txt".into());
        delete.request_indices = vec![4];
        let mut rename = PlannedWrite::new_move_rename(
            extra.join("old.txt"),
            "child/old.txt".into(),
            MoveDestination::new(
                extra.join("new.txt"),
                "child/new.txt".into(),
                DiskSnapshot::Absent,
            ),
        );
        rename.request_indices = vec![1];

        let set = MutationSet::from_plans(
            &[write, delete, rename],
            &[(root.clone(), root.clone()), (extra.clone(), extra.clone())],
            &root,
            EditEffects::Applied,
            RollbackState::NotRun,
        );
        assert_eq!(
            set.created_paths,
            vec![root.join("a.txt"), extra.join("new.txt")]
        );
        assert_eq!(set.deleted_paths, vec![root.join("gone.txt")]);
        assert_eq!(set.renamed_paths.len(), 1);
        assert_eq!(set.applied_edit_indices, vec![1, 2, 4]);
        assert_eq!(set.affected_roots, vec![root, extra]);
        assert!(set.possible_dirty_paths.is_empty());
    }

    #[test]
    fn nested_writable_roots_are_all_invalidated_for_writes_and_rollbacks() {
        let base = PathBuf::from("C:/repo");
        let middle = base.join("pkg");
        let nested = middle.join("src");
        let file = nested.join("a.ts");
        let roots = [base.clone(), middle, nested, base.join("other")];
        let writable = roots.clone().map(|root| (root.clone(), root));
        let plan = PlannedWrite::new_write(file.clone(), "pkg/src/a.ts".into(), false);
        let write = MutationSet::from_plans(
            &[plan],
            &writable,
            &base,
            EditEffects::Applied,
            RollbackState::NotRun,
        );
        let rollback = MutationSet::for_paths(
            [file],
            &writable,
            &base,
            EditEffects::Applied,
            RollbackState::Completed,
        );
        for mutation in [write, rollback] {
            assert_eq!(mutation.affected_roots, roots[..3]);
        }
    }

    #[test]
    fn unknown_effects_mark_all_mutation_paths_dirty() {
        let root = PathBuf::from("C:/repo");
        let mut rename = PlannedWrite::new_move_rename(
            root.join("old"),
            "old".into(),
            MoveDestination::new(root.join("new"), "new".into(), DiskSnapshot::Absent),
        );
        rename.request_indices = vec![0];
        let set = MutationSet::from_plans(
            &[rename],
            &[(root.clone(), root.clone())],
            &root,
            EditEffects::Unknown,
            RollbackState::Unknown,
        );
        assert_eq!(set.possible_dirty_paths.len(), 2);
        assert_eq!(set.rollback, RollbackState::Unknown);
    }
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

pub(crate) use agyrs_verify::runner::VerifyStatus;

/// Add stable machine-readable edit state alongside the human-readable receipt.
/// Preserve other fields such as a retained verification log or lock-owner details.
pub(crate) fn with_edit_state(
    output: ToolOutput,
    effects: EditEffects,
    verify_status: VerifyStatus,
) -> ToolOutput {
    let mut output = verify_status.with_receipt(output, effects.as_str());
    let data = output.structured_content.get_or_insert_default();
    data["effects"] = effects.as_str().into();
    data["verify_status"] = verify_status.as_str().into();
    if effects == EditEffects::Unknown {
        data["rollback"] = "unknown".into();
    }
    output
}

pub fn without_edits(output: ToolOutput, requested_verify: bool) -> ToolOutput {
    let status = if requested_verify {
        VerifyStatus::Skipped
    } else {
        VerifyStatus::NotRun
    };
    with_edit_state(output, EditEffects::None, status)
}

pub const MAX_EDITS_PER_CALL: usize = 100;
pub(crate) const EXAMPLE_APPLY_EDITS: &str = r#"{"cwd":"C:\\path\\to\\repo","edits":[{"path":"src/index.ts","hunks":[{"target":"old","replacement":"new"}]}]}"#;

pub(crate) const MAX_EDIT_FILE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PatchChange {
    pub(crate) old_bytes: std::ops::Range<usize>,
    pub(crate) new_bytes: std::ops::Range<usize>,
    pub(crate) old_lines: std::ops::Range<usize>,
}

/// Verified coordinates from a parsed unified diff. Context lines anchor the match
/// but are excluded from the byte ranges written to disk.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PatchAnchor {
    pub(crate) old_start: Option<usize>,
    /// Context anchor lines from `@@ <anchor>` / `@@ @@ <anchor>` headers (trimmed, non-empty).
    pub(crate) context_anchors: Vec<String>,
    /// True for Codex-style `@@ <anchor>` headers where anchors must resolve explicitly.
    /// False for `@@ @@ <note>` headers where an unmatched trailing note falls back on unique hunks.
    pub(crate) anchors_required: bool,
    pub(crate) changes: Vec<PatchChange>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct EditHunk {
    pub(crate) config_path: Option<String>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum VerifyShell {
    Bash,
    Pwsh,
    Python,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifySpec {
    pub record: bool,
    pub shell: Option<VerifyShell>,
    pub foreground_wait_ms: Option<u64>,
    pub command: String,
    pub cwd: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SymbolEditKind {
    Replace,
    Insert(InsertMode),
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolEditOp {
    pub symbol: String,
    pub kind: SymbolEditKind,
    pub replacement: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AstEdit {
    pub language: String,
    pub pattern: String,
    pub replacement: String,
    pub match_id: Option<String>,
    pub expected_matches: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct FileEditInput {
    pub path: String,
    pub expected_rev: Option<String>,
    pub ast: Option<AstEdit>,
    pub patch: Option<String>,
    pub ignore_indentation: bool,
    pub hunks: Vec<EditHunk>,
    pub create: Option<String>,
    pub overwrite: bool,
    /// Permit a large whole-file shrink with an omission marker on this edit only.
    pub allow_truncation: bool,
    pub delete: bool,
    pub rename_to: Option<String>,
    pub replace_symbol: Option<String>,
    pub insert_symbol: Option<String>,
    pub symbol_edits: Vec<SymbolEditOp>,
}

#[derive(Debug, Clone, Default)]
pub struct ApplyEditsRequest {
    pub edits: Vec<FileEditInput>,
    pub dry_run: bool,
    pub plan_id: Option<String>,
    pub preview_format: bool,
    pub auto_mark: bool,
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
    pub(crate) checkpoint_root: PathBuf,
    pub(crate) read_only_dirs: Vec<(PathBuf, PathBuf)>,
    pub(crate) all_entries: Vec<MergedEditEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct MergedEditEntry {
    pub(crate) request_indices: Vec<usize>,
    pub(crate) expected_rev: Option<String>,
    pub(crate) abs_path: PathBuf,
    pub(crate) write_target_path: PathBuf,
    pub(crate) rel_path: String,
    pub(crate) create: Option<String>,
    pub(crate) overwrite: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) allow_truncation: bool,
    pub(crate) delete: bool,
    pub(crate) rename_to_abs: Option<PathBuf>,
    pub(crate) rename_target_path: Option<PathBuf>,
    pub(crate) rename_rel_path: Option<String>,
    pub(crate) hunks: Vec<EditHunk>,
    pub(crate) symbol_ops: Vec<SymbolEditOp>,
    pub(crate) ast_ops: Vec<AstEdit>,
}

impl MergedEditEntry {
    pub(crate) fn has_text_edits(&self) -> bool {
        !self.hunks.is_empty() || !self.symbol_ops.is_empty() || !self.ast_ops.is_empty()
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
    pub(crate) stamp: FileChangeStamp,
}

impl CasMetadata {
    pub(crate) fn from_fs(meta: &std::fs::Metadata, stamp: FileChangeStamp) -> Self {
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            captured_at: SystemTime::now(),
            stamp,
        }
    }
}

/// Snapshot of a disk entry's pre-commit state captured during Phase 1 planning
/// (shared by both source paths and rename destinations).
#[derive(Debug, Clone, Default)]
pub(crate) enum DiskSnapshot {
    /// Entry was absent on disk at planning time (or expected absent).
    #[default]
    Absent,
    /// Path is being vacated by an earlier `Delete` or `MoveRename` in the same batch;
    /// CAS defers to the vacating plan and rollback does not restore the prior occupant.
    VacatedInBatch,
    /// Entry existed as a regular file with captured bytes and optional CAS metadata.
    RegularFile {
        bytes: Vec<u8>,
        meta: Option<CasMetadata>,
    },
    /// Entry existed as a symbolic link pointing to `target`.
    Symlink { target: PathBuf },
}

impl DiskSnapshot {
    pub(crate) fn regular(bytes: Vec<u8>, meta: Option<CasMetadata>) -> Self {
        Self::RegularFile { bytes, meta }
    }

    pub(crate) fn symlink(target: PathBuf) -> Self {
        Self::Symlink { target }
    }

    pub(crate) fn existed(&self) -> bool {
        matches!(self, Self::RegularFile { .. } | Self::Symlink { .. })
    }

    pub(crate) fn is_vacated_in_batch(&self) -> bool {
        matches!(self, Self::VacatedInBatch)
    }

    pub(crate) fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::RegularFile { bytes, .. } => Some(bytes.as_slice()),
            _ => None,
        }
    }

    pub(crate) fn meta(&self) -> Option<&CasMetadata> {
        match self {
            Self::RegularFile { meta, .. } => meta.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn symlink_target(&self) -> Option<&Path> {
        match self {
            Self::Symlink { target } => Some(target.as_path()),
            _ => None,
        }
    }
}

/// Destination state for a cross-path rename (non-case-only move).
#[derive(Debug, Clone)]
pub(crate) struct MoveDestination {
    pub(crate) target_path: PathBuf,
    pub(crate) rel_path: String,
    /// Actual on-disk casing of the overwritten destination when different from `target_path`
    /// (Windows case-preserving overwrite restore).
    pub(crate) original_path: Option<PathBuf>,
    pub(crate) snapshot: DiskSnapshot,
}

impl MoveDestination {
    pub(crate) fn new(target_path: PathBuf, rel_path: String, snapshot: DiskSnapshot) -> Self {
        Self {
            target_path,
            rel_path,
            original_path: None,
            snapshot,
        }
    }

    pub(crate) fn restore_path(&self) -> &Path {
        self.original_path.as_deref().unwrap_or(&self.target_path)
    }
}

/// Operation kind of a `PlannedWrite`, carrying variant-specific destination fields so
/// invalid flag/Option combinations are unrepresentable at compile time.
#[derive(Debug, Clone)]
pub(crate) enum PlanOp {
    /// Write or create a file at `write_target_path`.
    Write { created: bool },
    /// Delete the entry at `write_target_path`.
    Delete,
    /// Windows case-only rename of the same path identity (`foo.rs` -> `Foo.rs`).
    CaseOnlyRename {
        target_path: PathBuf,
        rel_path: String,
    },
    /// Cross-path rename / move from `write_target_path` to `dest.target_path`.
    MoveRename(Box<MoveDestination>),
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedWrite {
    pub(crate) request_indices: Vec<usize>,
    pub(crate) op: PlanOp,
    pub(crate) write_target_path: PathBuf,
    pub(crate) rel_path: String,
    pub(crate) source: DiskSnapshot,
    pub(crate) new_bytes: Vec<u8>,
    /// File entry to restore if a checkpoint captured a symbolic link.
    pub(crate) restore_link: Option<PathBuf>,
    pub(crate) hunk_count: usize,
    pub(crate) line_delta: isize,
    pub(crate) replace_symlink_entry: bool,
    pub(crate) is_no_op: bool,
    pub(crate) has_ast: bool,
    pub(crate) bound_preview: bool,
    pub(crate) match_notes: Vec<String>,
    pub(crate) diff_old_text: Option<String>,
    pub(crate) diff_new_text: Option<String>,
}

impl MergedEditEntry {
    pub(crate) fn new_plan(&self, op: PlanOp, path: PathBuf) -> PlannedWrite {
        let mut plan = PlannedWrite::new(op, path, self.rel_path.clone());
        plan.request_indices.clone_from(&self.request_indices);
        plan.has_ast = !self.ast_ops.is_empty();
        plan
    }
}

impl PlannedWrite {
    pub(crate) fn needs_snapshot_check(&self) -> bool {
        !self.is_no_op || self.has_ast || self.bound_preview
    }

    pub(crate) fn new(op: PlanOp, write_target_path: PathBuf, rel_path: String) -> Self {
        Self {
            request_indices: Vec::new(),
            op,
            write_target_path,
            rel_path,
            source: DiskSnapshot::Absent,
            new_bytes: Vec::new(),
            restore_link: None,
            hunk_count: 0,
            line_delta: 0,
            replace_symlink_entry: false,
            is_no_op: false,
            has_ast: false,
            bound_preview: false,
            match_notes: Vec::new(),
            diff_old_text: None,
            diff_new_text: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_write(write_target_path: PathBuf, rel_path: String, created: bool) -> Self {
        Self::new(PlanOp::Write { created }, write_target_path, rel_path)
    }

    pub(crate) fn new_delete(write_target_path: PathBuf, rel_path: String) -> Self {
        Self::new(PlanOp::Delete, write_target_path, rel_path)
    }

    #[cfg(test)]
    pub(crate) fn new_case_rename(
        write_target_path: PathBuf,
        rel_path: String,
        target_path: PathBuf,
        target_rel_path: String,
    ) -> Self {
        Self::new(
            PlanOp::CaseOnlyRename {
                target_path,
                rel_path: target_rel_path,
            },
            write_target_path,
            rel_path,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_move_rename(
        write_target_path: PathBuf,
        rel_path: String,
        dest: MoveDestination,
    ) -> Self {
        Self::new(
            PlanOp::MoveRename(Box::new(dest)),
            write_target_path,
            rel_path,
        )
    }

    pub(crate) fn is_delete(&self) -> bool {
        matches!(self.op, PlanOp::Delete)
    }

    pub(crate) fn is_write(&self) -> bool {
        matches!(self.op, PlanOp::Write { .. })
    }

    pub(crate) fn is_rename(&self) -> bool {
        matches!(
            self.op,
            PlanOp::CaseOnlyRename { .. } | PlanOp::MoveRename(_)
        )
    }

    pub(crate) fn is_created(&self) -> bool {
        matches!(self.op, PlanOp::Write { created: true })
    }

    pub(crate) fn vacates_source(&self) -> bool {
        !self.is_no_op && matches!(self.op, PlanOp::Delete | PlanOp::MoveRename(_))
    }

    pub(crate) fn rename_target_path(&self) -> Option<&Path> {
        match &self.op {
            PlanOp::CaseOnlyRename { target_path, .. } => Some(target_path.as_path()),
            PlanOp::MoveRename(dest) => Some(dest.target_path.as_path()),
            PlanOp::Write { .. } | PlanOp::Delete => None,
        }
    }

    pub(crate) fn rename_rel_path(&self) -> Option<&str> {
        match &self.op {
            PlanOp::CaseOnlyRename { rel_path, .. } => Some(rel_path.as_str()),
            PlanOp::MoveRename(dest) => Some(dest.rel_path.as_str()),
            PlanOp::Write { .. } | PlanOp::Delete => None,
        }
    }

    pub(crate) fn effective_path(&self) -> &Path {
        self.rename_target_path().unwrap_or(&self.write_target_path)
    }

    /// A pure rename carries the link entry itself unless we are replacing it.
    pub(crate) fn published_link(&self) -> Option<&Path> {
        self.restore_link.as_deref().or_else(|| {
            (self.is_rename() && !self.replace_symlink_entry && self.hunk_count == 0)
                .then_some(self.source.symlink_target())
                .flatten()
        })
    }

    pub(crate) fn effective_rel_path(&self) -> &str {
        self.rename_rel_path().unwrap_or(&self.rel_path)
    }

    pub(crate) fn destination_snapshot(&self) -> Option<&DiskSnapshot> {
        match &self.op {
            PlanOp::MoveRename(dest) => Some(&dest.snapshot),
            _ => None,
        }
    }

    pub(crate) fn destination_vacated_in_batch(&self) -> bool {
        match &self.op {
            PlanOp::Write { .. } => self.source.is_vacated_in_batch(),
            PlanOp::MoveRename(dest) => dest.snapshot.is_vacated_in_batch(),
            PlanOp::Delete | PlanOp::CaseOnlyRename { .. } => false,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct EditFailure {
    pub(crate) request_indices: Vec<usize>,
    pub(crate) rel_path: Option<String>,
    pub(crate) message: String,
}

impl EditFailure {
    pub(crate) fn for_entry(entry: &MergedEditEntry, message: String) -> Self {
        Self {
            request_indices: entry.request_indices.clone(),
            rel_path: Some(entry.rel_path.clone()),
            message,
        }
    }

    pub(crate) fn for_plan(plan: &PlannedWrite, rel_path: &str, message: String) -> Self {
        Self {
            request_indices: plan.request_indices.clone(),
            rel_path: Some(rel_path.to_owned()),
            message,
        }
    }

    #[cfg(test)]
    pub(crate) fn unattributed(message: String) -> Self {
        Self {
            request_indices: Vec::new(),
            rel_path: None,
            message,
        }
    }
}

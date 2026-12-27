//! Track writes outside the edit API for the lifetime of a resident server.
//! The index may be cold, evicted, or intentionally unwatched (temporary roots).
mod pyright;

use super::{LspClient, LspDetectedServer, LspError, open_doc_key};
use crate::types::LspLanguage;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint, is_agy_transient_file};
use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

const MAX_PATHS: usize = 256;
const MAX_UNCHECKED_PROBE_PASSES: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
struct UncheckedName {
    seq: u64,
    strict_missing: bool,
}

struct Pending {
    generation: u64,
    unchecked_seq: u64,
    python_configs: pyright::Inputs,
    paths: HashMap<PathBuf, u64>,
    unchecked_names: HashMap<PathBuf, UncheckedName>,
    pending_rename_from: usize,
    extended: bool,
    gap: bool,
}

impl Default for Pending {
    fn default() -> Self {
        Self {
            generation: 0,
            unchecked_seq: 0,
            python_configs: pyright::Inputs::default(),
            paths: HashMap::new(),
            unchecked_names: HashMap::new(),
            pending_rename_from: 0,
            extended: true,
            gap: false,
        }
    }
}

fn is_transient_rel(rel: &str) -> bool {
    rel.rsplit('/').next().is_some_and(is_agy_transient_file)
}

fn is_cpp_configuration(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        name.eq_ignore_ascii_case("compile_commands.json")
            || name.eq_ignore_ascii_case("compile_flags.txt")
            || name.eq_ignore_ascii_case(".clangd")
    })
}

fn is_ignored_dir_rel(rel: &str, language: LspLanguage) -> bool {
    rel.split('/').any(|part| {
        part.eq_ignore_ascii_case(".git")
            || part.eq_ignore_ascii_case("__pycache__")
            || (language == LspLanguage::Rust && part.eq_ignore_ascii_case("target"))
    })
}

fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut joined = root.to_path_buf();
    for part in rel.split('/').filter(|part| !part.is_empty()) {
        joined.push(part);
    }
    joined
}

impl Pending {
    fn is_python_config(&self, path: &Path) -> bool {
        path.file_name().is_some_and(|name| {
            name.eq_ignore_ascii_case("pyrightconfig.json")
                || name.eq_ignore_ascii_case("pyproject.toml")
        }) || self.python_configs.watched.contains(&open_doc_key(path))
    }

    fn relevant(&self, language: LspLanguage, path: &Path) -> bool {
        if LspLanguage::from_path(path) == Some(language) {
            return true;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return false;
        };
        let name = name.to_ascii_lowercase();
        match language {
            LspLanguage::Python => name == "setup.cfg" || self.is_python_config(path),
            LspLanguage::TypeScript => name.ends_with(".json"),
            LspLanguage::Go => matches!(name.as_str(), "go.mod" | "go.sum" | "go.work"),
            LspLanguage::Rust => matches!(
                name.as_str(),
                "cargo.toml" | "cargo.lock" | "rust-project.json" | "rust-analyzer.toml"
            ),
            LspLanguage::Cpp => {
                is_cpp_configuration(path)
                    || matches!(
                        name.rsplit_once('.'),
                        Some((_, "inc" | "inl" | "ipp" | "tcc" | "tpp"))
                    )
            }
        }
    }

    fn synchronized(&self, generation: u64) -> bool {
        self.generation == generation
            && self.paths.is_empty()
            && self.unchecked_names.is_empty()
            && !self.gap
    }

    fn acknowledge(&mut self, sent: &HashMap<PathBuf, u64>) {
        self.paths
            .retain(|path, generation| sent.get(path) != Some(generation));
    }

    fn acknowledge_unchecked(&mut self, probed: &HashMap<PathBuf, UncheckedName>) {
        self.unchecked_names.retain(|path, entry| {
            probed
                .get(path)
                .is_none_or(|checked| checked.seq != entry.seq)
        });
    }

    fn mark_gap(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending_rename_from = 0;
        self.gap = true;
    }

    fn track_unchecked(&mut self, path: PathBuf, strict_missing: bool) {
        self.unchecked_seq = self.unchecked_seq.wrapping_add(1);
        let seq = self.unchecked_seq;
        self.unchecked_names
            .entry(path)
            .and_modify(|entry| {
                entry.seq = seq;
                entry.strict_missing |= strict_missing;
            })
            .or_insert(UncheckedName {
                seq,
                strict_missing,
            });
    }

    fn observe(&mut self, root: &Path, language: LspLanguage, event: notify::Result<Event>) {
        if self.gap {
            return;
        }
        let Ok(event) = event else {
            self.mark_gap();
            return;
        };
        if event.need_rescan() {
            self.mark_gap();
            return;
        }
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        if matches!(
            event.kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::Both))
        ) && event.paths.len() == 2
        {
            let mut paths = event.paths.into_iter();
            if let (Some(from), Some(to)) = (paths.next(), paths.next()) {
                self.observe_path(
                    root,
                    language,
                    EventKind::Modify(ModifyKind::Name(RenameMode::From)),
                    &from,
                );
                if !self.gap {
                    self.observe_path(
                        root,
                        language,
                        EventKind::Modify(ModifyKind::Name(RenameMode::To)),
                        &to,
                    );
                }
            }
            return;
        }
        for path in event.paths {
            self.observe_path(root, language, event.kind, &path);
            if self.gap {
                return;
            }
        }
    }

    fn observe_path(&mut self, root: &Path, language: LspLanguage, kind: EventKind, path: &Path) {
        let Some(rel) = rel_posix_under(root, path) else {
            if matches!(kind, EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                && self.pending_rename_from > 0
            {
                self.pending_rename_from -= 1;
                self.mark_gap();
            }
            return;
        };
        let normalized = join_rel(root, &rel);
        if language == LspLanguage::Cpp && is_cpp_configuration(path) {
            // clangd may keep using the old compile command after a watched
            // file notification. Recreate it on the next semantic request so
            // every open translation unit picks up the new configuration.
            self.mark_gap();
            return;
        }
        // Search exclusions do not define a language's import scope. A
        // vendored module or a generated declaration is a real dependency.
        let transient = is_transient_rel(&rel);
        let ignored_dir = is_ignored_dir_rel(&rel, language);
        let ignored = transient || ignored_dir;

        if matches!(kind, EventKind::Modify(ModifyKind::Name(RenameMode::To))) {
            let from_tracked = self.pending_rename_from > 0;
            self.pending_rename_from = self.pending_rename_from.saturating_sub(1);
            if ignored {
                // Atomic two-step swaps hop through transient `.agy-bak-*` files;
                // only renames into ignored directories (e.g. `deps.v1 -> __pycache__`)
                // need strict missing/dir probing.
                if from_tracked && !transient {
                    self.track_unchecked(normalized, true);
                    if self.unchecked_names.len() > MAX_PATHS {
                        self.mark_gap();
                    }
                }
                return;
            }
            let file = self.relevant(language, path);
            if file {
                self.track_unchecked(normalized.clone(), false);
                self.generation = self.generation.wrapping_add(1);
                self.paths.insert(normalized, self.generation);
            } else {
                self.track_unchecked(normalized, false);
            }
            if self.paths.len() > MAX_PATHS || self.unchecked_names.len() > MAX_PATHS {
                self.mark_gap();
            }
            return;
        }

        if matches!(kind, EventKind::Remove(RemoveKind::File)) {
            self.unchecked_names.remove(&normalized);
            if ignored {
                return;
            }
            if self.relevant(language, path) {
                self.generation = self.generation.wrapping_add(1);
                self.paths.insert(normalized, self.generation);
                if self.paths.len() > MAX_PATHS {
                    self.mark_gap();
                }
            }
            return;
        }

        if ignored {
            if matches!(kind, EventKind::Remove(RemoveKind::Folder))
                && self
                    .unchecked_names
                    .get(&normalized)
                    .is_some_and(|entry| entry.strict_missing)
            {
                self.mark_gap();
            }
            return;
        }

        // A subtree may move without events for its children. Windows
        // rename events omit the directory flag even on NTFS.
        let file = self.relevant(language, path);
        let check_name = match kind {
            EventKind::Remove(RemoveKind::Folder) | EventKind::Create(CreateKind::Folder) => {
                self.mark_gap();
                return;
            }
            // In fallback mode (`!self.extended`), ReadDirectoryChangesW emits
            // `RemoveKind::Any` for both files and directories, so even a name
            // matching `relevant()` (e.g. directory `decimal.js`) must mark gap.
            EventKind::Remove(RemoveKind::Any) if self.extended && file => false,
            EventKind::Remove(RemoveKind::Any | RemoveKind::Other) => {
                self.mark_gap();
                return;
            }
            EventKind::Create(CreateKind::File) => false,
            EventKind::Create(CreateKind::Any | CreateKind::Other) => true,
            EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                if path.extension().is_none() {
                    self.mark_gap();
                    return;
                }
                self.pending_rename_from = self.pending_rename_from.saturating_add(1);
                false
            }
            EventKind::Modify(ModifyKind::Name(_)) => true,
            _ => false,
        };
        if !file && !check_name {
            return;
        }
        if check_name && file {
            self.track_unchecked(normalized.clone(), false);
            self.generation = self.generation.wrapping_add(1);
            self.paths.insert(normalized, self.generation);
        } else if check_name {
            self.track_unchecked(normalized, false);
        } else {
            self.generation = self.generation.wrapping_add(1);
            self.paths.insert(normalized, self.generation);
        }
        if self.paths.len() > MAX_PATHS || self.unchecked_names.len() > MAX_PATHS {
            self.mark_gap();
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Version {
    Removed,
    Present {
        path: PathBuf,
        fp: FileFingerprint,
        stamp: FileChangeStamp,
        created_sent: bool,
        old_case_uri: Option<String>,
    },
}

fn version(path: PathBuf) -> Option<Version> {
    match FileChangeStamp::probe_regular_file(&path) {
        Some((fp, stamp)) if stamp != FileChangeStamp::default() => Some(Version::Present {
            path,
            fp,
            stamp,
            created_sent: false,
            old_case_uri: None,
        }),
        None if matches!(path.try_exists(), Ok(false)) => Some(Version::Removed),
        _ => None,
    }
}

fn merge_version(
    base: Option<&Version>,
    current: Option<Version>,
    want_created: bool,
    want_old_case: Option<String>,
) -> (bool, Option<Version>) {
    match current {
        None => (true, None),
        Some(Version::Removed) => (base != Some(&Version::Removed), Some(Version::Removed)),
        Some(Version::Present {
            path, fp, stamp, ..
        }) => match base {
            Some(Version::Present {
                path: prev_path,
                fp: prev_fp,
                stamp: prev_stamp,
                created_sent: prev_created,
                old_case_uri: prev_old_case,
            }) if *prev_path == path && *prev_fp == fp && *prev_stamp == stamp => {
                let needs_created = want_created && !*prev_created;
                let needs_old_case =
                    want_old_case.is_some() && want_old_case.as_deref() != prev_old_case.as_deref();
                let next = Version::Present {
                    path,
                    fp,
                    stamp,
                    created_sent: *prev_created || want_created,
                    old_case_uri: want_old_case.or_else(|| prev_old_case.clone()),
                };
                (needs_created || needs_old_case, Some(next))
            }
            _ => (
                true,
                Some(Version::Present {
                    path,
                    fp,
                    stamp,
                    created_sent: want_created,
                    old_case_uri: want_old_case,
                }),
            ),
        },
    }
}

// A destination such as deps.v2 can be a whole subtree. Probe only the
// new names on demand, outside the watcher thread and all sync locks.
fn resolve_unchecked_names(pending: &Mutex<Pending>) -> bool {
    for _ in 0..MAX_UNCHECKED_PROBE_PASSES {
        let probed = {
            let pending = pending.lock();
            if pending.gap {
                return false;
            }
            if pending.unchecked_names.is_empty() {
                return true;
            }
            pending.unchecked_names.clone()
        };
        let subtree = probed
            .iter()
            .any(|(path, entry)| match path.symlink_metadata() {
                Ok(meta) => meta.is_dir(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => entry.strict_missing,
                Err(_) => true,
            });
        let mut pending = pending.lock();
        if subtree {
            pending.mark_gap();
            return false;
        }
        pending.acknowledge_unchecked(&probed);
        if pending.gap {
            return false;
        }
        if pending.unchecked_names.is_empty() {
            return true;
        }
    }
    let pending = pending.lock();
    !pending.gap && pending.unchecked_names.is_empty()
}

async fn resolve_unchecked_names_async(pending: &Arc<Mutex<Pending>>) -> bool {
    {
        let state = pending.lock();
        if state.gap {
            return false;
        }
        if state.unchecked_names.is_empty() {
            return true;
        }
    }
    let pending = Arc::clone(pending);
    tokio::task::spawn_blocking(move || resolve_unchecked_names(&pending))
        .await
        .unwrap_or(false)
}

fn should_fallback_from_extended(err: &notify::Error) -> bool {
    !match &err.kind {
        notify::ErrorKind::PathNotFound => true,
        notify::ErrorKind::Io(io_err) => matches!(
            io_err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        ),
        _ => false,
    }
}

fn select_changes(
    project_root: &Path,
    delivered: &HashMap<String, Version>,
    explicit: Option<(&[PathBuf], &HashSet<String>)>,
    batch: Option<&HashMap<PathBuf, u64>>,
) -> (Vec<PathBuf>, HashMap<String, Option<Version>>) {
    let mut changes = Vec::new();
    let mut versions: HashMap<String, Option<Version>> = HashMap::new();
    let mut consider = |path: &PathBuf| {
        let canon = canonicalize_best_effort(path);
        // Deliberate root-boundary filter for watcher events: symlinks whose
        // target escapes `project_root` are ignored. When such a link is
        // deleted, `canonicalize_best_effort` preserves its lexical path under
        // `project_root`, so `DELETED` is still emitted.
        if explicit.is_none() && rel_posix_under(project_root, &canon).is_none() {
            return;
        }
        // Both spellings address the same document. Keep the actual name
        // in the version so a later rename back is still a real change, while
        // tracking whether `CREATED` and `old_case_uri` were already delivered
        // so two broker peers routing the same commit stay deduplicated.
        let key = open_doc_key(&canon);
        let want_old_case = explicit.and_then(|_| super::watched::old_case_uri(path, &canon));
        let want_created =
            want_old_case.is_some() || explicit.is_some_and(|(_, created)| created.contains(&key));
        let current = version(canon);
        let prior = delivered.get(&key);
        let (should_send, _) =
            merge_version(prior, current.clone(), want_created, want_old_case.clone());
        if should_send {
            changes.push(path.clone());
            let base = versions.get(&key).map_or(prior, Option::as_ref);
            let (_, merged) = merge_version(base, current, want_created, want_old_case);
            versions.insert(key, merged);
        }
    };
    if let Some((paths, _)) = explicit {
        for path in paths {
            consider(path);
        }
    } else if let Some(batch) = batch {
        for path in batch.keys() {
            consider(path);
        }
    }
    (changes, versions)
}

pub(super) struct ExternalChanges {
    _watcher: RecommendedWatcher,
    pending: Arc<Mutex<Pending>>,
    delivered: AsyncMutex<HashMap<String, Version>>,
}

impl ExternalChanges {
    fn resolve_unchecked_names(&self) -> bool {
        resolve_unchecked_names(&self.pending)
    }

    fn can_reuse(&self) -> bool {
        self.resolve_unchecked_names()
    }

    pub(super) fn start(server: &LspDetectedServer) -> Option<Self> {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let start_with = |config: Config| -> notify::Result<RecommendedWatcher> {
            let queue = Arc::clone(&pending);
            let root = server.project_root.clone();
            let language = server.language;
            let mut watcher = RecommendedWatcher::new(
                move |event| {
                    queue.lock().observe(&root, language, event);
                },
                config,
            )?;
            watcher.watch(&server.project_root, RecursiveMode::Recursive)?;
            Ok(watcher)
        };
        let watcher = match start_with(Config::default().with_windows_extended_information(true)) {
            Ok(watcher) => watcher,
            Err(err) if should_fallback_from_extended(&err) => {
                pending.lock().extended = false;
                start_with(Config::default()).ok()?
            }
            Err(_) => return None,
        };
        if server.language == LspLanguage::Python {
            let configs = pyright::config_inputs(&server.project_root, &server.project_root);
            pending.lock().python_configs = configs;
        }
        // A gap cannot be repaired by resending open documents alone. On the
        // next request let the manager obtain a fresh server and project graph.
        Some(Self {
            _watcher: watcher,
            pending,
            delivered: AsyncMutex::default(),
        })
    }
}

impl LspClient {
    pub(super) fn external_generation(&self) -> u64 {
        self.external
            .as_ref()
            .map_or(0, |w| w.pending.lock().generation)
    }

    pub(super) async fn external_is_current(&self, generation: u64) -> bool {
        if !self.configuration_is_current() {
            return false;
        }
        let Some(external) = &self.external else {
            return true;
        };
        resolve_unchecked_names_async(&external.pending).await
            && external.pending.lock().synchronized(generation)
    }

    /// A status probe must not perform or acknowledge pending filesystem checks.
    /// Actual acquisition still resolves the names before deciding whether to reuse.
    pub(crate) fn status_is_current(&self) -> bool {
        !self.is_dead()
            && self.configuration_is_current()
            && self.external.as_ref().is_none_or(|external| {
                let pending = external.pending.lock();
                !pending.gap && pending.unchecked_names.is_empty()
            })
    }

    pub(crate) fn can_reuse(&self) -> bool {
        !self.is_dead()
            && self.configuration_is_current()
            && self
                .external
                .as_ref()
                .is_none_or(ExternalChanges::can_reuse)
    }

    pub(crate) async fn notify_files_changed(
        &self,
        paths: &[PathBuf],
        created: &HashSet<String>,
    ) -> Result<(), LspError> {
        if self.detected.language == LspLanguage::Cpp
            && paths.iter().any(|path| is_cpp_configuration(path))
        {
            if let Some(external) = &self.external {
                external.pending.lock().mark_gap();
            } else {
                self.invalidate_configuration();
            }
            return Ok(());
        }
        let Some(external) = &self.external else {
            return self.send_file_changes(paths, created).await;
        };
        self.deliver_changes(
            external,
            &self.detected.project_root,
            Some((paths, created)),
        )
        .await
    }

    pub(crate) async fn flush_external_changes(
        &self,
        boundary_root: &Path,
        cap: Option<Duration>,
    ) -> Result<(), LspError> {
        let Some(external) = &self.external else {
            return Ok(());
        };
        let budget = crate::timeouts::query_timeout(cap);
        tokio::time::timeout(
            budget,
            Box::pin(async {
                resolve_unchecked_names_async(&external.pending).await;
                self.deliver_changes(external, boundary_root, None).await
            }),
        )
        .await
        .map_err(|_| LspError::Timeout {
            method: "workspace/didChangeWatchedFiles".into(),
            timeout_ms: crate::client_ready::timeout_ms(budget),
        })?
    }

    // A single edit can arrive directly, via another broker client and via
    // notify. Replaying it would invalidate diagnostics a second time without
    // necessarily causing the language server to publish another result.
    async fn deliver_changes(
        &self,
        external: &ExternalChanges,
        boundary_root: &Path,
        explicit: Option<(&[PathBuf], &HashSet<String>)>,
    ) -> Result<(), LspError> {
        let mut delivered = external.delivered.lock().await;
        if external.pending.lock().gap {
            return Err(LspError::Protocol {
                method: "workspace/didChangeWatchedFiles".into(),
                message:
                    "workspace changes invalidated this session; restart the language server before querying diagnostics"
                        .into(),
            });
        }
        // Leave events pending on cancellation. A newer event for the same
        // path during the send has its own generation and survives this ACK.
        let batch = explicit
            .is_none()
            .then(|| external.pending.lock().paths.clone());
        let (changes, versions) = select_changes(
            &self.detected.project_root,
            &delivered,
            explicit,
            batch.as_ref(),
        );
        if self.detected.language == LspLanguage::Python {
            let (local_change, recheck) = {
                let pending = external.pending.lock();
                (
                    changes.iter().any(|path| pending.is_python_config(path)),
                    pending.python_configs.recheck && explicit.is_none(),
                )
            };
            if local_change || recheck {
                let project = self.detected.project_root.clone();
                let boundary = boundary_root.to_path_buf();
                let configs = tokio::task::spawn_blocking(move || {
                    pyright::config_inputs(&project, &canonicalize_best_effort(&boundary))
                })
                .await
                .map_err(std::io::Error::other)?;
                if !local_change && external.pending.lock().python_configs.shared != configs.shared
                {
                    let seq = self.transport.diagnostic_sequence();
                    self.notify_python_configuration().await?;
                    self.record_workspace_change(seq);
                }
                external.pending.lock().python_configs = configs;
            }
        }
        let empty = HashSet::new();
        self.send_file_changes(&changes, explicit.map_or(&empty, |(_, created)| created))
            .await?;
        for (key, value) in versions {
            if delivered.len() >= MAX_PATHS {
                delivered.clear();
            }
            if let Some(value) = value {
                delivered.insert(key, value);
            } else {
                delivered.remove(&key);
            }
        }
        if let Some(batch) = batch {
            external.pending.lock().acknowledge(&batch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "agyrs-lsp-external-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create external test temp dir");
            Self(canonicalize_best_effort(&path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn pyright_watches_the_active_config_chain_and_newly_created_inputs() {
        let dir = TempDir::new("python-config");
        let root = dir.path();
        let settings = root.join("settings");
        std::fs::create_dir(&settings).unwrap();
        let project = root.join("pyproject.toml");
        let base = settings.join("base.jsonc");
        let rules = root.join("rules.toml");
        let missing = root.join("missing.rules");
        std::fs::write(
            &project,
            "[tool.pyright]\nextends = 'settings/base.jsonc'\n",
        )
        .unwrap();
        std::fs::write(&base, r#"{/* shared */ "extends":"../rules.toml",}"#).unwrap();
        std::fs::write(&rules, "[tool.basedpyright]\nextends = 'missing.rules'\n").unwrap();
        let mut pending = Pending {
            python_configs: pyright::config_inputs(root, root),
            ..Pending::default()
        };
        for path in [&project, &base, &rules, &missing] {
            assert!(pending.relevant(LspLanguage::Python, path));
        }
        assert!(!pending.relevant(LspLanguage::Python, &root.join("unrelated.json")));
        pending.observe(
            root,
            LspLanguage::Python,
            Ok(Event::new(EventKind::Create(CreateKind::File)).add_path(missing.clone())),
        );
        assert!(pending.paths.contains_key(&missing));
        std::fs::write(&missing, r#"{"extends":"settings/base.jsonc"}"#).unwrap();
        assert_eq!(pyright::config_inputs(root, root), pending.python_configs);

        // A new primary configuration replaces the TOML chain. The outside
        // path cannot become a watch target even when it does not yet exist.
        let primary = root.join("pyrightconfig.json");
        std::fs::write(&primary, r#"{"extends":"../outside.json"}"#).unwrap();
        assert_eq!(
            pyright::config_inputs(root, root).watched,
            HashSet::from([open_doc_key(&primary)])
        );
    }

    #[test]
    fn pyright_rechecks_only_inherited_siblings_inside_the_workspace() {
        let dir = TempDir::new("python-boundary");
        let workspace = dir.path().join("workspace");
        let project = workspace.join("package");
        let shared = workspace.join("shared");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir(&shared).unwrap();
        let primary = project.join("pyrightconfig.json");
        let base = shared.join("base.json");
        let outside = dir.path().join("outside.json");
        std::fs::write(&primary, r#"{"extends":"../shared/base.json"}"#).unwrap();
        std::fs::write(&base, r#"{"extends":"../../outside.json"}"#).unwrap();
        std::fs::write(&outside, r#"{"extends":"workspace/package/other.json"}"#).unwrap();

        let narrow = pyright::config_inputs(&project, &project);
        assert_eq!(narrow.watched, HashSet::from([open_doc_key(&primary)]));
        assert!(narrow.shared.is_empty());
        let inputs = pyright::config_inputs(&project, &workspace);
        assert!(inputs.recheck);
        assert_eq!(
            inputs.watched,
            HashSet::from([open_doc_key(&primary), open_doc_key(&base)])
        );
        assert_eq!(inputs.shared.len(), 1);
        assert_eq!(inputs.shared[0].0, base);
        std::fs::write(&outside, "{}").unwrap();
        assert_eq!(pyright::config_inputs(&project, &workspace), inputs);
        std::fs::write(&base, "{}").unwrap();
        assert_ne!(
            pyright::config_inputs(&project, &workspace).shared,
            inputs.shared
        );
        assert_eq!(pyright::config_inputs(&project, &project), narrow);
    }

    #[test]
    fn replacing_a_source_file_does_not_drop_the_server_on_an_untyped_delete() {
        let root = Path::new(r"C:\project");
        let path = root.join("a.ts");
        let tmp = root.join(".agy-tmp-1-2.tmp");
        let mut pending = Pending::default();
        // Windows reports the destination as deleted before the staged file
        // takes its place, even though the final operation is one replacement.
        for event in [
            Event::new(EventKind::Create(CreateKind::File)).add_path(tmp.clone()),
            Event::new(EventKind::Remove(RemoveKind::Any)).add_path(path.clone()),
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From))).add_path(tmp),
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To))).add_path(path.clone()),
        ] {
            pending.observe(root, LspLanguage::TypeScript, Ok(event));
        }
        assert!(!pending.gap);
        assert_eq!(pending.paths.len(), 1);
        assert_eq!(pending.paths[&path], pending.generation);
    }

    #[test]
    fn cpp_compiler_configuration_changes_invalidate_the_resident_session() {
        let root = Path::new(r"C:\project");
        for name in ["compile_commands.json", "compile_flags.txt", ".clangd"] {
            let path = root.join(name);
            let mut pending = Pending::default();
            pending.observe(
                root,
                LspLanguage::Cpp,
                Ok(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path)),
            );
            assert!(pending.gap, "{name} must make clangd non-reusable");
            assert!(!pending.synchronized(pending.generation));
        }
    }

    #[test]
    fn a_write_during_delivery_cannot_be_acknowledged_by_an_older_batch() {
        let root = Path::new(r"C:\project");
        let change =
            || Ok(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("dep.py")));
        let mut pending = Pending::default();
        pending.observe(root, LspLanguage::Python, change());
        let sent = pending.paths.clone();
        pending.observe(root, LspLanguage::Python, change());
        pending.acknowledge(&sent);
        // A new query starts here, after the second event but before delivery.
        assert!(!pending.synchronized(pending.generation));
        let sent = pending.paths.clone();
        pending.acknowledge(&sent);
        assert!(pending.synchronized(pending.generation));
        let moved = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(root.join("vendor"));
        pending.observe(root, LspLanguage::Python, Ok(moved));
        assert!(!pending.synchronized(pending.generation));
        assert!(pending.gap);
    }

    #[test]
    fn typed_removals_and_creations_distinguish_irrelevant_files_from_relevant_named_folders() {
        let root = Path::new(r"C:\project");
        let notes = root.join("notes.txt");
        let source = root.join("a.ts");
        let mut pending = Pending::default();

        pending.observe(
            root,
            LspLanguage::TypeScript,
            Ok(Event::new(EventKind::Create(CreateKind::File)).add_path(notes.clone())),
        );
        assert!(!pending.gap);
        assert_eq!(pending.generation, 0);
        assert!(pending.paths.is_empty());
        assert!(pending.unchecked_names.is_empty());

        pending.observe(
            root,
            LspLanguage::TypeScript,
            Ok(
                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                    .add_path(notes.clone()),
            ),
        );
        assert_eq!(pending.generation, 0);
        assert!(pending.unchecked_names.contains_key(&notes));

        pending.observe(
            root,
            LspLanguage::TypeScript,
            Ok(Event::new(EventKind::Remove(RemoveKind::File)).add_path(notes)),
        );
        assert!(!pending.gap);
        assert_eq!(pending.generation, 0);
        assert!(pending.paths.is_empty());
        assert!(pending.unchecked_names.is_empty());
        assert!(pending.synchronized(0));

        pending.observe(
            root,
            LspLanguage::TypeScript,
            Ok(Event::new(EventKind::Remove(RemoveKind::File)).add_path(source.clone())),
        );
        assert!(!pending.gap);
        assert_eq!(pending.generation, 1);
        assert_eq!(pending.paths.get(&source), Some(&1));

        for (language, dir_name) in [
            (LspLanguage::TypeScript, "decimal.js"),
            (LspLanguage::TypeScript, "deps.json"),
            (LspLanguage::Rust, "deps.rs"),
        ] {
            let mut removed = Pending::default();
            removed.observe(
                root,
                language,
                Ok(Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(root.join(dir_name))),
            );
            assert!(
                removed.gap,
                "removing folder {dir_name} must mark gap even when relevant() matches"
            );

            let mut created = Pending::default();
            created.observe(
                root,
                language,
                Ok(Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join(dir_name))),
            );
            assert!(created.gap, "creating folder {dir_name} must mark gap");
        }
    }

    #[test]
    fn renaming_dotted_directory_into_ignored_dir_marks_gap_while_ignored_internal_rename_does_not()
    {
        for (tag, language, target_name, create_target) in [
            ("pycache-present", LspLanguage::Python, "__pycache__", true),
            ("pycache-missing", LspLanguage::Python, "__pycache__", false),
            ("rust-target", LspLanguage::Rust, "target", true),
            ("git-dir", LspLanguage::TypeScript, ".git", true),
        ] {
            let dir = TempDir::new(tag);
            let root = dir.path();
            if create_target {
                std::fs::create_dir(root.join(target_name)).unwrap();
            }
            let pending = Mutex::new(Pending::default());
            {
                let mut guard = pending.lock();
                guard.observe(
                    root,
                    language,
                    Ok(
                        Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                            .add_path(root.join("deps.v1")),
                    ),
                );
                guard.observe(
                    root,
                    language,
                    Ok(
                        Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                            .add_path(root.join(target_name)),
                    ),
                );
            }
            assert!(
                !resolve_unchecked_names(&pending),
                "{tag}: renaming deps.v1 -> {target_name} must mark gap"
            );
            assert!(pending.lock().gap, "{tag}: gap must be set");
        }

        // Chained rename: deps.v1 -> deps.v2 -> __pycache__
        let chain_dir = TempDir::new("rename-chain");
        let chain_root = chain_dir.path();
        std::fs::create_dir(chain_root.join("__pycache__")).unwrap();
        let chain_pending = Mutex::new(Pending::default());
        {
            let mut guard = chain_pending.lock();
            for (mode, name) in [
                (RenameMode::From, "deps.v1"),
                (RenameMode::To, "deps.v2"),
                (RenameMode::From, "deps.v2"),
                (RenameMode::To, "__pycache__"),
            ] {
                guard.observe(
                    chain_root,
                    LspLanguage::Python,
                    Ok(Event::new(EventKind::Modify(ModifyKind::Name(mode)))
                        .add_path(chain_root.join(name))),
                );
            }
        }
        assert!(!resolve_unchecked_names(&chain_pending));
        assert!(chain_pending.lock().gap);

        // Internal rename inside ignored target/ must never trigger gap.
        let target_dir = TempDir::new("target-internal");
        let target_root = target_dir.path();
        std::fs::create_dir_all(target_root.join("target").join("b")).unwrap();
        let target_pending = Mutex::new(Pending::default());
        {
            let mut guard = target_pending.lock();
            guard.observe(
                target_root,
                LspLanguage::Rust,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                        .add_path(target_root.join("target").join("a")),
                ),
            );
            guard.observe(
                target_root,
                LspLanguage::Rust,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                        .add_path(target_root.join("target").join("b")),
                ),
            );
        }
        assert!(resolve_unchecked_names(&target_pending));
        assert!(!target_pending.lock().gap);
        assert!(target_pending.lock().synchronized(0));
    }

    #[test]
    fn irrelevant_rename_drains_unchecked_names_without_bumping_generation() {
        let dir = TempDir::new("unchecked-drain");
        let root = dir.path();
        let notes = root.join("notes.txt");
        let other = root.join("other.txt");
        std::fs::write(&notes, "hello\n").unwrap();
        std::fs::write(&other, "world\n").unwrap();

        let pending = Mutex::new(Pending::default());
        let gen_before = pending.lock().generation;
        {
            let mut guard = pending.lock();
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                        .add_path(root.join("draft.txt")),
                ),
            );
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                        .add_path(notes.clone()),
                ),
            );
            assert_eq!(guard.generation, gen_before);
            assert!(guard.unchecked_names.contains_key(&notes));
            assert!(!guard.synchronized(gen_before));
        }

        assert!(resolve_unchecked_names(&pending));
        {
            let guard = pending.lock();
            assert_eq!(guard.generation, gen_before);
            assert!(guard.unchecked_names.is_empty());
            assert!(guard.synchronized(gen_before));
        }

        // Probed names are removed by difference even if generation advances
        // and new unchecked names arrive while probing outside the lock.
        {
            let mut guard = pending.lock();
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                        .add_path(notes.clone()),
                ),
            );
            let probed = guard.unchecked_names.clone();
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("a.ts"))),
            );
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                        .add_path(other.clone()),
                ),
            );
            guard.acknowledge_unchecked(&probed);
            assert!(!guard.unchecked_names.contains_key(&notes));
            assert!(guard.unchecked_names.contains_key(&other));

            // Re-inserting an already-probed path before ACK bumps its seq so it is retained.
            let probed_other = guard.unchecked_names.clone();
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                        .add_path(other.clone()),
                ),
            );
            guard.acknowledge_unchecked(&probed_other);
            assert!(guard.unchecked_names.contains_key(&other));

            let sent = guard.paths.clone();
            guard.acknowledge(&sent);
        }
        assert!(resolve_unchecked_names(&pending));
        assert!(pending.lock().unchecked_names.is_empty());

        // Real directory rename must mark gap and fail synchronization.
        let moved_dir = root.join("deps.v2");
        std::fs::create_dir(&moved_dir).unwrap();
        let gen_before_dir = pending.lock().generation;
        assert!(pending.lock().synchronized(gen_before_dir));
        {
            let mut guard = pending.lock();
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                        .add_path(root.join("deps.v1")),
                ),
            );
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                        .add_path(moved_dir),
                ),
            );
        }
        assert!(!resolve_unchecked_names(&pending));
        assert!(pending.lock().gap);
        assert_ne!(pending.lock().generation, gen_before_dir);
        assert!(!pending.lock().synchronized(gen_before_dir));
    }

    #[test]
    fn select_changes_does_not_suppress_explicit_created_or_old_case_uri() {
        let dir = TempDir::new("deliver-dedup");
        let root = dir.path();
        let file = root.join("Foo.ts");
        std::fs::write(&file, "export const x = 1;\n").unwrap();

        let canon = canonicalize_best_effort(&file);
        let key = open_doc_key(&canon);
        let current = version(canon.clone()).expect("regular file must produce a version");
        let delivered = HashMap::from([(key.clone(), current)]);
        let empty = HashSet::new();

        // Identical watcher event and plain explicit notification are deduplicated.
        let batch = HashMap::from([(canon.clone(), 1u64)]);
        let (watcher_changes, _) = select_changes(root, &delivered, None, Some(&batch));
        assert!(watcher_changes.is_empty());
        let (plain_changes, _) = select_changes(
            root,
            &delivered,
            Some((std::slice::from_ref(&canon), &empty)),
            None,
        );
        assert!(plain_changes.is_empty());

        // Explicit created flag bypasses dedup when watcher only sent CHANGED.
        let created = HashSet::from([key.clone()]);
        let (created_changes, created_versions) = select_changes(
            root,
            &delivered,
            Some((std::slice::from_ref(&canon), &created)),
            None,
        );
        assert_eq!(created_changes, vec![canon.clone()]);

        // Explicit old-case path spelling bypasses dedup so old URI gets DELETED,
        // and a duplicate peer notification for the same rename is then deduplicated.
        let old_case = root.join("foo.ts");
        assert!(crate::client::watched::old_case_uri(&old_case, &canon).is_some());
        let rename_paths = [old_case, canon.clone()];
        let (case_changes, case_versions) =
            select_changes(root, &delivered, Some((&rename_paths, &created)), None);
        assert_eq!(case_changes, rename_paths);

        let mut after_created = delivered.clone();
        for (k, v) in created_versions {
            if let Some(v) = v {
                after_created.insert(k, v);
            }
        }
        let (dup_created, _) = select_changes(
            root,
            &after_created,
            Some((std::slice::from_ref(&canon), &created)),
            None,
        );
        assert!(dup_created.is_empty());

        let mut after_rename = delivered;
        for (k, v) in case_versions {
            if let Some(v) = v {
                after_rename.insert(k, v);
            }
        }
        let (dup_rename, _) =
            select_changes(root, &after_rename, Some((&rename_paths, &created)), None);
        assert!(dup_rename.is_empty());
        let (watcher_after_rename, _) = select_changes(root, &after_rename, None, Some(&batch));
        assert!(watcher_after_rename.is_empty());
        assert!(after_rename.contains_key(&key));
    }

    #[test]
    fn start_returns_none_when_project_root_cannot_be_watched() {
        let dir = TempDir::new("watcher-start");
        let missing_server = LspDetectedServer {
            language: LspLanguage::TypeScript,
            server_name: "ts".into(),
            program: PathBuf::from("ts"),
            args: Vec::new(),
            project_root: dir.path().join("missing-root"),
            unwrapped_shim: None,
            tsserver_path: None,
        };
        assert!(ExternalChanges::start(&missing_server).is_none());

        let existing_server = LspDetectedServer {
            project_root: dir.path().to_path_buf(),
            ..missing_server
        };
        let external = ExternalChanges::start(&existing_server)
            .expect("existing directory should start watcher");
        assert!(external.can_reuse());
    }

    #[test]
    fn interleaved_renames_and_fallback_remove_any_preserve_gap() {
        let dir = TempDir::new("interleaved-and-fallback");
        let root = dir.path();
        std::fs::create_dir_all(root.join("__pycache__")).unwrap();

        // Concurrent/interleaved renames must not drop pending_rename_from on the first To.
        let pending = Mutex::new(Pending::default());
        pending.lock().observe(
            root,
            LspLanguage::Python,
            Ok(
                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                    .add_path(root.join("a.py")),
            ),
        );
        pending.lock().observe(
            root,
            LspLanguage::Python,
            Ok(
                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                    .add_path(root.join("deps.v1")),
            ),
        );
        pending.lock().observe(
            root,
            LspLanguage::Python,
            Ok(
                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                    .add_path(root.join("b.py")),
            ),
        );
        pending.lock().observe(
            root,
            LspLanguage::Python,
            Ok(
                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                    .add_path(root.join("__pycache__")),
            ),
        );
        assert!(!resolve_unchecked_names(&pending));
        assert!(pending.lock().gap);

        // Fallback mode (`extended = false`) must treat RemoveKind::Any on `decimal.js` as gap.
        let mut fallback = Pending {
            extended: false,
            ..Pending::default()
        };
        fallback.observe(
            root,
            LspLanguage::TypeScript,
            Ok(Event::new(EventKind::Remove(RemoveKind::Any)).add_path(root.join("decimal.js"))),
        );
        assert!(fallback.gap);

        // Two-step atomic case-rename hop (`a.ts -> .a.ts.agy-bak-1 -> A.ts`) must not mark gap.
        let hop_target = root.join("A.ts");
        std::fs::write(&hop_target, "export const v = 1;\n").unwrap();
        let hop_pending = Mutex::new(Pending::default());
        {
            let mut guard = hop_pending.lock();
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                        .add_path(root.join("a.ts")),
                ),
            );
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                        .add_path(root.join(".a.ts.agy-bak-1-1")),
                ),
            );
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                        .add_path(root.join(".a.ts.agy-bak-1-1")),
                ),
            );
            guard.observe(
                root,
                LspLanguage::TypeScript,
                Ok(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                        .add_path(hop_target),
                ),
            );
        }
        assert!(resolve_unchecked_names(&hop_pending));
        assert!(!hop_pending.lock().gap);
    }
}

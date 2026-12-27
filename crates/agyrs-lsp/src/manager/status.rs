use super::{LspManager, SlotUseGuard, build_slot_snapshot};
use crate::client::LspClient;
use crate::detect::{SUPPORTED_LANGUAGES, find_project_root};
use crate::types::{
    LspDiagnostic, LspLanguage, LspServerState, LspServerStatusSnapshot, LspStatusSnapshot,
};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, to_posix_path};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

impl LspManager {
    pub(super) fn warm_client(
        &self,
        file: &Path,
        boundary_root: &Path,
    ) -> Option<(Arc<LspClient>, SlotUseGuard<'_>)> {
        if self.is_disabled() {
            return None;
        }
        let language = LspLanguage::from_path(file)?;
        let root = canonicalize_best_effort(&find_project_root(file, language, boundary_root));
        let slots = self.slots.lock();
        let slot = slots.get(&(root, language))?;
        let guard = slot.client.lock();
        let client = guard.as_ref()?;
        if !client.is_ready()
            || *slot.state.lock() != LspServerState::Ready
            || (slot.in_use.load(std::sync::atomic::Ordering::Acquire) == 0
                && slot.last_used_at.lock().elapsed() >= self.idle_timeout)
        {
            return None;
        }
        slot.touch(self.next_tick());
        let client = Arc::clone(client);
        let lease = SlotUseGuard::acquire(self, Arc::clone(slot));
        drop(guard);
        drop(slots);
        client.can_reuse().then_some((client, lease))
    }

    pub async fn diagnostics_if_warm(
        &self,
        file: &Path,
        boundary_root: &Path,
        timeout: Duration,
    ) -> Option<Vec<LspDiagnostic>> {
        let (client, _lease) = self.warm_client(file, boundary_root)?;
        tokio::time::timeout(timeout, async {
            client
                .flush_external_changes(boundary_root, Some(timeout))
                .await?;
            client.diagnostics(file, timeout).await
        })
        .await
        .ok()?
        .ok()
    }

    pub async fn diagnostics_for_revision_if_warm(
        &self,
        file: &Path,
        boundary_root: &Path,
        rev: &str,
        before: Option<&str>,
        timeout: Duration,
    ) -> Option<Vec<LspDiagnostic>> {
        let (client, _lease) = self.warm_client(file, boundary_root)?;
        tokio::time::timeout(timeout, async {
            client
                .flush_external_changes(boundary_root, Some(timeout))
                .await
                .ok()?;
            client
                .diagnostics_for_revision(file, rev, before, timeout)
                .await
        })
        .await
        .ok()?
    }

    /// Look up a broker's already-canonical project key without probing disk or PATH.
    pub fn running_server(
        &self,
        project: &Path,
        lang: LspLanguage,
    ) -> Option<LspServerStatusSnapshot> {
        let slot = self
            .slots
            .lock()
            .get(&(project.to_owned(), lang))
            .cloned()?;
        let client = slot.client.lock().clone()?;
        Some(build_slot_snapshot(project, lang, &slot, Some(client)))
    }

    pub fn status_snapshot(&self, workspace_roots: &[PathBuf]) -> LspStatusSnapshot {
        let disabled = self.is_disabled();
        let mut servers: Vec<LspServerStatusSnapshot> = Vec::new();
        // Copy handles only. Resolving stopped slots may touch the filesystem.
        let slots = self.slots.lock().clone();
        for ((root, lang), slot) in &slots {
            let client = slot.client.lock().clone();
            servers.push(build_slot_snapshot(root, *lang, slot, client));
        }

        for ws_root in workspace_roots {
            let canon_ws = canonicalize_best_effort(ws_root);
            for lang in SUPPORTED_LANGUAGES {
                if slots.keys().any(|(root, language)| {
                    *language == lang && rel_posix_under(&canon_ws, root).is_some()
                }) {
                    continue;
                }
                let detected_opt = self.resolve_server_for_slot(lang, &canon_ws).ok();
                let server_name = detected_opt.as_ref().map_or_else(
                    || lang.as_str().to_string(),
                    |detected| detected.server_name.clone(),
                );
                servers.push(LspServerStatusSnapshot {
                    language: lang,
                    server_name,
                    project_root: to_posix_path(&canon_ws.to_string_lossy()),
                    installed: detected_opt.is_some(),
                    state: LspServerState::Stopped,
                    last_error: None,
                    open_documents: 0,
                    active_progress_tokens: 0,
                    pid: None,
                });
            }
        }

        servers.sort_by(|left, right| {
            left.project_root
                .cmp(&right.project_root)
                .then(left.language.cmp(&right.language))
        });
        LspStatusSnapshot {
            disabled,
            max_servers: self.max_servers,
            idle_timeout_secs: self.idle_timeout.as_secs(),
            servers,
        }
    }
}

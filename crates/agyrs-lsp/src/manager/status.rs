use super::{LspManager, SlotUseGuard, build_slot_snapshot};
use crate::detect::{detect_available_servers, find_project_root};
use crate::types::{
    LspDiagnostic, LspLanguage, LspServerState, LspServerStatusSnapshot, LspStatusSnapshot,
};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, to_posix_path};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

impl LspManager {
    pub async fn diagnostics_if_warm(
        &self,
        file: &Path,
        boundary_root: &Path,
        timeout: Duration,
    ) -> Option<Vec<LspDiagnostic>> {
        if self.is_disabled() {
            return None;
        }
        let language = LspLanguage::from_path(file)?;
        let root = canonicalize_best_effort(&find_project_root(file, language, boundary_root));
        let lease = {
            let slots = self.slots.lock();
            let slot = slots.get(&(root, language))?;
            SlotUseGuard::acquire(self, Arc::clone(slot))
        };
        let client = lease.slot.client.lock().as_ref().cloned()?;
        if client.is_dead() || *lease.slot.state.lock() != LspServerState::Ready {
            return None;
        }
        lease.slot.touch(self.next_tick());
        tokio::time::timeout(timeout, client.diagnostics(file, timeout))
            .await
            .ok()?
            .ok()
    }

    pub fn status_snapshot(&self, workspace_roots: &[PathBuf]) -> LspStatusSnapshot {
        let disabled = self.is_disabled();
        let mut servers: Vec<LspServerStatusSnapshot> = Vec::new();
        let mut seen_keys: Vec<(PathBuf, LspLanguage)> = Vec::new();

        {
            let map = self.slots.lock();
            for ((root, lang), slot) in map.iter() {
                seen_keys.push((root.clone(), *lang));
                servers.push(build_slot_snapshot(root, *lang, slot));
            }
        }

        for ws_root in workspace_roots {
            let canon_ws = canonicalize_best_effort(ws_root);
            for (lang, detected_opt) in detect_available_servers(&canon_ws) {
                let proj_root = detected_opt.as_ref().map_or_else(
                    || canon_ws.clone(),
                    |detected| detected.project_root.clone(),
                );
                let already_listed = seen_keys.iter().any(|(root, language)| {
                    *language == lang
                        && (root == &proj_root || rel_posix_under(&canon_ws, root).is_some())
                });
                if already_listed {
                    continue;
                }
                let server_name = detected_opt.as_ref().map_or_else(
                    || lang.as_str().to_string(),
                    |detected| detected.server_name.clone(),
                );
                servers.push(LspServerStatusSnapshot {
                    language: lang,
                    server_name,
                    project_root: to_posix_path(&proj_root.to_string_lossy()),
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

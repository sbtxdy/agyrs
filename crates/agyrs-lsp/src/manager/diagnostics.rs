use super::{BoxedGroupFuture, LspManager, join_all_boxed, query_timeout};
use crate::client::MAX_OPEN_DOCS;
use crate::detect::find_project_root;
use crate::types::{LspDiagnostic, LspError, LspLanguage};
use agyrs_core::paths::canonicalize_best_effort;
use std::collections::{HashMap, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::Semaphore;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct LspFileDiagnostics {
    pub server_name: String,
    /// Revision of the raw document queried, including its original line endings.
    pub revision: String,
    pub diagnostics: Vec<LspDiagnostic>,
    pub flycheck_pending: bool,
}

type FileDiagResult = Result<LspFileDiagnostics, LspError>;

#[derive(Clone, Copy)]
struct BatchDiagBudget {
    per_file_cap: Duration,
    overall_deadline: tokio::time::Instant,
    total_budget: Duration,
}

fn batch_budget_exhausted_err(total_budget: Duration) -> LspError {
    LspError::Timeout {
        method: "diagnostics (shared batch budget exhausted)".to_string(),
        timeout_ms: crate::client_ready::timeout_ms(total_budget),
    }
}

impl LspManager {
    /// Queries diagnostics for a single file, returning `(server_name, diagnostics)`.
    pub async fn diagnostics_for_file(
        &self,
        file: &Path,
        boundary_root: &Path,
        timeout: Option<Duration>,
    ) -> Result<(String, Vec<LspDiagnostic>), LspError> {
        let lang = LspLanguage::from_path(file)
            .ok_or_else(|| LspError::UnsupportedLanguage(file.display().to_string()))?;
        let project_root = find_project_root(file, lang, boundary_root);
        let (client, _lease) = self
            .get_or_start_client(&project_root, boundary_root, lang, None)
            .await?;
        let server_name = client.detected().server_name.clone();
        let diags = client.diagnostics(file, query_timeout(timeout)).await?;
        Ok((server_name, diags))
    }

    /// Queries diagnostics for multiple files, batching per project, language and workspace
    /// to avoid O(N^2) open-document resyncs and executing distinct groups concurrently while
    /// strictly preserving input path order.
    pub async fn diagnostics_for_files(
        &self,
        targets: &[(&Path, &Path)],
        per_file_cap: Duration,
        total_budget: Duration,
    ) -> Vec<Result<(String, Vec<LspDiagnostic>), LspError>> {
        self.diagnostics_for_files_with_status(targets, per_file_cap, total_budget)
            .await
            .into_iter()
            .map(|res| res.map(|file| (file.server_name, file.diagnostics)))
            .collect()
    }

    /// Includes diagnostic completeness even when the server returned zero items.
    pub async fn diagnostics_for_files_with_status(
        &self,
        targets: &[(&Path, &Path)],
        per_file_cap: Duration,
        total_budget: Duration,
    ) -> Vec<FileDiagResult> {
        if targets.is_empty() {
            return Vec::new();
        }
        let budget = BatchDiagBudget {
            per_file_cap: query_timeout(Some(per_file_cap)),
            overall_deadline: tokio::time::Instant::now() + total_budget,
            total_budget,
        };
        let mut results: Vec<Option<FileDiagResult>> = (0..targets.len()).map(|_| None).collect();

        let mut group_order = Vec::new();
        let mut groups: HashMap<_, Vec<(usize, PathBuf)>> = HashMap::new();
        for (idx, &(file, boundary_root)) in targets.iter().enumerate() {
            let Some(lang) = LspLanguage::from_path(file) else {
                results[idx] = Some(Err(LspError::UnsupportedLanguage(
                    file.display().to_string(),
                )));
                continue;
            };
            let project_root =
                canonicalize_best_effort(&find_project_root(file, lang, boundary_root));
            let key = (project_root, lang, boundary_root);
            match groups.entry(key) {
                Entry::Occupied(mut occ) => {
                    occ.get_mut().push((idx, file.to_path_buf()));
                }
                Entry::Vacant(vac) => {
                    group_order.push(vac.key().clone());
                    vac.insert(vec![(idx, file.to_path_buf())]);
                }
            }
        }

        let concurrency = Semaphore::new(self.max_servers.max(1));
        let mut group_futs: Vec<BoxedGroupFuture<'_, Vec<(usize, FileDiagResult)>>> =
            Vec::with_capacity(group_order.len());
        for key in group_order {
            let Some(group_items) = groups.remove(&key) else {
                continue;
            };
            let (project_root, lang, boundary_root) = key;
            group_futs.push(Box::pin(self.run_diagnostics_group(
                project_root,
                lang,
                boundary_root,
                group_items,
                budget,
                &concurrency,
            )));
        }

        for group_outputs in join_all_boxed(group_futs).await {
            for (idx, res) in group_outputs {
                results[idx] = Some(res);
            }
        }

        results
            .into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    Err(LspError::Protocol {
                        method: "diagnostics".to_string(),
                        message: "Missing batch diagnostics slot".to_string(),
                    })
                })
            })
            .collect()
    }

    async fn run_diagnostics_group(
        &self,
        project_root: PathBuf,
        lang: LspLanguage,
        boundary_root: &Path,
        group_items: Vec<(usize, PathBuf)>,
        budget: BatchDiagBudget,
        concurrency: &Semaphore,
    ) -> Vec<(usize, FileDiagResult)> {
        let remaining = budget
            .overall_deadline
            .saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            let err = batch_budget_exhausted_err(budget.total_budget);
            return group_items
                .into_iter()
                .map(|(idx, _)| (idx, Err(err.clone_for_batch())))
                .collect();
        }
        let _permit =
            match tokio::time::timeout_at(budget.overall_deadline, concurrency.acquire()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) | Err(_) => {
                    let err = batch_budget_exhausted_err(budget.total_budget);
                    return group_items
                        .into_iter()
                        .map(|(idx, _)| (idx, Err(err.clone_for_batch())))
                        .collect();
                }
            };
        let remaining = budget
            .overall_deadline
            .saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            let err = batch_budget_exhausted_err(budget.total_budget);
            return group_items
                .into_iter()
                .map(|(idx, _)| (idx, Err(err.clone_for_batch())))
                .collect();
        }
        let (client, _lease) = match self
            .get_or_start_client(&project_root, boundary_root, lang, Some(remaining))
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                return group_items
                    .into_iter()
                    .map(|(idx, _)| (idx, Err(err.clone_for_batch())))
                    .collect();
            }
        };
        let mut output = Vec::with_capacity(group_items.len());
        // Never evict an earlier batch target before querying its diagnostics.
        for chunk in group_items.chunks(MAX_OPEN_DOCS) {
            if tokio::time::Instant::now() >= budget.overall_deadline {
                output.extend(
                    chunk.iter().map(|(idx, _)| {
                        (*idx, Err(batch_budget_exhausted_err(budget.total_budget)))
                    }),
                );
                continue;
            }
            let batch_paths: Vec<PathBuf> = chunk.iter().map(|(_, p)| p.clone()).collect();
            let pending_at_start = client.flycheck_pending();
            let batch_res = client
                .diagnostics_batch(
                    &batch_paths,
                    budget.per_file_cap,
                    budget.overall_deadline,
                    budget.total_budget,
                )
                .await;
            let flycheck_pending = pending_at_start || client.flycheck_pending();
            for ((idx, _), result) in chunk.iter().zip(batch_res) {
                let file = result.map(|(revision, diagnostics)| LspFileDiagnostics {
                    server_name: client.detected().server_name.clone(),
                    revision,
                    diagnostics,
                    flycheck_pending,
                });
                output.push((*idx, file));
            }
        }
        output
    }
}

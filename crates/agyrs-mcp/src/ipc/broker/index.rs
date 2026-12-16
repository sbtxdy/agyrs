//! Shared read-only index operations used by the synchronous inspection passes on Rayon.
use super::wire::{Query, checked};
use super::{MAX_REQUEST, request};
use agyrs_analyze::inspection::{self, SiteKind};
use agyrs_core::AstAnalyzer;
use agyrs_core::lang::detect_file_lang;
use agyrs_core::paths::rel_posix_under;
use agyrs_core::workspace::{FileChangeStamp, WorkspaceEngine};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum Lookup {
    Definitions {
        symbol: String,
        caller_name: Option<String>,
    },
    Uses {
        symbol: String,
        file: PathBuf,
        line: usize,
        free: bool,
        limit: usize,
    },
    Tests {
        file: PathBuf,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Definitions {
    pub rows: Vec<(String, usize, String)>,
    pub partial: bool,
    #[serde(default)]
    pub missing_grammars: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "SiteKind")]
enum Kind {
    Direct,
    Registration,
    FunctionValue,
    Reference,
    Unconfirmed,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Usage {
    pub path: PathBuf,
    pub line: usize,
    #[serde(with = "Kind")]
    pub kind: SiteKind,
    pub snippet: String,
}

#[derive(Clone)]
pub(crate) struct IndexClient(Handle);

impl IndexClient {
    pub fn current() -> Option<Self> {
        super::eligible(agyrs_lsp::LspManager::global()).then(|| Self(Handle::current()))
    }

    // Called on a Rayon thread, never on the runtime executing the pipe IO.
    pub fn lookup<T: DeserializeOwned>(
        &self,
        root: &Path,
        lookup: Lookup,
        deadline: Instant,
    ) -> Option<T> {
        let budget = deadline.checked_duration_since(Instant::now())?;
        self.0.block_on(async {
            let query = Query::Index {
                parser_abi: TreeSitterAstAnalyzer.snapshot_abi()?.to_owned(),
                lookup,
                budget,
            };
            tokio::time::timeout(budget, request(root, query, true))
                .await
                .ok()?
        })
    }
}

pub(super) fn lookup(root: &Path, lookup: Lookup, budget: Duration) -> Option<Value> {
    let deadline = Instant::now() + budget.min(MAX_REQUEST);
    let engine = WorkspaceEngine::global();
    let repo = engine.get_or_create_repo_at_root(root.to_owned());
    repo.sync_if_needed(false);
    // Revalidate cached postings even after a missed notification. The stamp also
    // detects a same-length replacement with its last-write time restored.
    let changed = {
        let state = repo.read_state();
        if !state.has_healthy_catalog() {
            return None;
        }
        let mut changed = Vec::new();
        for entry in &state.files {
            if Instant::now() >= deadline {
                return None;
            }
            if FileChangeStamp::probe_regular_file(&entry.abs_path)
                != Some((entry.fingerprint, entry.stamp))
            {
                changed.push(entry.abs_path.clone());
            }
        }
        changed
    };
    if !changed.is_empty() {
        engine.invalidate_paths(&changed);
    }
    let ast = &TreeSitterAstAnalyzer;
    let relative = |file: &Path| rel_posix_under(root, &checked(root, file)?);
    match lookup {
        Lookup::Definitions {
            symbol,
            caller_name,
        } => {
            let language = caller_name
                .as_deref()
                .and_then(|name| detect_file_lang(Path::new(name)));
            let scan = inspection::definitions_with_filter(
                root,
                &symbol,
                ast,
                Some(engine),
                deadline,
                Some(&|path| {
                    caller_name.is_none() || inspection::compatible_source(language, path)
                }),
            )
            .ok()?;
            let rows: Vec<_> = scan
                .defs
                .into_iter()
                .map(|d| (d.rel_path, d.start_line, d.kind))
                .collect();
            let missing_grammars: Vec<_> = scan
                .missing_grammars
                .into_iter()
                .map(str::to_owned)
                .collect();
            serde_json::to_value(Definitions {
                rows,
                partial: scan.partial,
                missing_grammars,
            })
            .ok()
        }
        Lookup::Uses {
            symbol,
            file,
            line,
            free,
            limit,
        } => {
            if line == 0 || !(1..=500).contains(&limit) {
                return None;
            }
            let (sites, truncated) = inspection::classified_uses(
                root,
                &symbol,
                (&relative(&file)?, line, free),
                ast,
                Some(engine),
                deadline,
                limit,
            )
            .ok()?;
            let sites: Vec<_> = sites
                .into_iter()
                .map(|s| Usage {
                    path: s.path,
                    line: s.line,
                    kind: s.kind,
                    snippet: s.snippet,
                })
                .collect();
            serde_json::to_value((sites, truncated)).ok()
        }
        Lookup::Tests { file } => serde_json::to_value(inspection::tier_one_checks(
            root,
            relative(&file)?,
            ast,
            Some(engine),
            deadline,
        ))
        .ok(),
    }
}

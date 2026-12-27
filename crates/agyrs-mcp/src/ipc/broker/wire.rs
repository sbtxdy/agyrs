//! The broker accepts data queries only. No host tool names, launch specs or edit plans.
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use agyrs_core::rev::sha256_hex;
use agyrs_lsp::{LspLanguage, LspServerStatusSnapshot, find_project_root, resolve_language_server};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Frame {
    pub root: PathBuf,
    pub query: Query,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) enum Query {
    Status,
    Diagnostics {
        targets: Vec<Slot>,
        per_file: Duration,
        budget: Duration,
    },
    Index {
        parser_abi: String,
        lookup: super::index::Lookup,
        budget: Duration,
    },
    Semantic {
        slot: Slot,
        request: Semantic,
    },
    InvalidatePaths {
        paths: Vec<PathBuf>,
        created: Vec<PathBuf>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum Semantic {
    Warmup,
    Inspect {
        position: (u32, u32),
        revision: String,
        budget: Duration,
        warm_only: bool,
        hint_lines: Option<(usize, usize)>,
    },
    References {
        position: (u32, u32),
        revision: String,
        include_declaration: bool,
        budget: Duration,
    },
    Hierarchy {
        position: (u32, u32),
        revision: String,
        incoming: bool,
        budget: Duration,
    },
}

#[derive(Serialize, Deserialize)]
pub(super) struct Status {
    pub pid: u32,
    pub lookups: u64,
    pub content_generation: Option<u64>,
    pub servers: Vec<(String, LspServerStatusSnapshot)>,
    #[serde(default)]
    pub updating: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Slot {
    pub file: PathBuf,
    pub project: PathBuf,
    pub language: LspLanguage,
    pub config: String,
}

impl Slot {
    // Resolve independently on both sides. A caller cannot choose what the broker executes.
    pub fn resolve(root: &Path, file: &Path) -> Option<Self> {
        let file = checked(root, file)?;
        let language = LspLanguage::from_path(&file)?;
        let project = checked(root, &find_project_root(&file, language, root))?;
        let config = fingerprint(language, &project)?;
        Some(Self {
            file,
            project,
            language,
            config,
        })
    }
}

pub(super) fn fingerprint(language: LspLanguage, project: &Path) -> Option<String> {
    let project = canonicalize_best_effort(project);
    let server = resolve_language_server(language, &project).ok()?;
    let settings = [
        "AGYRS_LSP_MAX_SERVERS",
        "AGYRS_LSP_IDLE_TIMEOUT_SECS",
        "AGYRS_LSP_QUERY_TIMEOUT_SECS",
        "AGYRS_LSP_START_TIMEOUT_SECS",
        "PATH",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "RUSTFLAGS",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTC",
        "VIRTUAL_ENV",
        "PYTHONPATH",
        "PYTHONHOME",
        "NODE_PATH",
        "NODE_OPTIONS",
        "GOPATH",
        "GOROOT",
        "GOFLAGS",
        "GOOS",
        "GOARCH",
        "CGO_ENABLED",
    ]
    .map(|name| std::env::var_os(name).map(|s| s.to_string_lossy().into_owned()));
    let config = serde_json::to_vec(&(env!("CARGO_PKG_VERSION"), server, settings)).ok()?;
    Some(sha256_hex(&config))
}

pub(super) fn checked(root: &Path, path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || rel_posix_under(root, path).is_none() {
        return None;
    }
    let path = canonicalize_best_effort(path);
    rel_posix_under(root, &path).map(|_| path)
}

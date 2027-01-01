use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;

/// Supported language backends for on-demand LSP proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspLanguage {
    Rust,
    TypeScript,
    Python,
    Go,
    Cpp,
}

impl LspLanguage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Python => "python",
            Self::Go => "go",
            Self::Cpp => "cpp",
        }
    }

    pub fn from_str_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rust" | "rs" => Some(Self::Rust),
            "typescript" | "ts" | "tsx" | "javascript" | "js" | "jsx" => Some(Self::TypeScript),
            "python" | "py" | "pyright" | "basedpyright" => Some(Self::Python),
            "go" | "golang" | "gopls" => Some(Self::Go),
            "c" | "c++" | "cpp" | "clangd" => Some(Self::Cpp),
            _ => None,
        }
    }

    pub fn from_path(path: &std::path::Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Some(Self::TypeScript),
            "py" | "pyi" => Some(Self::Python),
            "go" => Some(Self::Go),
            "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx" => Some(Self::Cpp),
            _ => None,
        }
    }

    pub fn language_id_for_path(self, path: &std::path::Path) -> &'static str {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());
        match (self, ext.as_deref()) {
            (Self::Rust, _) => "rust",
            (Self::TypeScript, Some("tsx")) => "typescriptreact",
            (Self::TypeScript, Some("jsx")) => "javascriptreact",
            (Self::TypeScript, Some("js" | "mjs" | "cjs")) => "javascript",
            (Self::TypeScript, _) => "typescript",
            (Self::Python, _) => "python",
            (Self::Go, _) => "go",
            (Self::Cpp, Some("c")) => "c",
            (Self::Cpp, _) => "cpp",
        }
    }

    pub fn env_override_var(self) -> &'static str {
        match self {
            Self::Rust => "AGYRS_LSP_RUST_BIN",
            Self::TypeScript => "AGYRS_LSP_TS_BIN",
            Self::Python => "AGYRS_LSP_PYTHON_BIN",
            Self::Go => "AGYRS_LSP_GO_BIN",
            Self::Cpp => "AGYRS_LSP_CPP_BIN",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspServerState {
    Stopped,
    Starting,
    Ready,
    Indexing,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDetectedServer {
    pub language: LspLanguage,
    pub server_name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub project_root: PathBuf,
    pub unwrapped_shim: Option<PathBuf>,
    #[serde(default)]
    pub tsserver_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspDiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

impl LspDiagnosticSeverity {
    pub fn from_lsp_code(code: Option<u64>) -> Self {
        match code {
            Some(1) => Self::Error,
            Some(2) => Self::Warning,
            Some(3) => Self::Information,
            _ => Self::Hint,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Information => "info",
            Self::Hint => "hint",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnosticRelated {
    pub path: PathBuf,
    /// 1-based start line.
    pub line: u32,
    /// 1-based UTF-8 byte column within the line.
    pub column: u32,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnostic {
    pub path: PathBuf,
    /// 1-based start line.
    pub line: u32,
    /// 1-based UTF-8 byte column within the line.
    pub column: u32,
    /// 1-based inclusive/exclusive end line.
    pub end_line: u32,
    /// 1-based end column.
    pub end_column: u32,
    pub severity: LspDiagnosticSeverity,
    pub code: Option<String>,
    pub source: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<LspDiagnosticRelated>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspLocation {
    pub path: PathBuf,
    /// 1-based start line.
    pub line: u32,
    /// 1-based UTF-8 byte column.
    pub column: u32,
    /// 1-based end line.
    pub end_line: u32,
    /// 1-based end column.
    pub end_column: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LspWorkspaceFileOp {
    Modify {
        path: PathBuf,
        expected_rev: String,
        patch: String,
        edit_count: usize,
    },
    Create {
        path: PathBuf,
        content: String,
        overwrite: bool,
        expected_rev: Option<String>,
    },
    Rename {
        path: PathBuf,
        rename_to: PathBuf,
        overwrite: bool,
        expected_rev: Option<String>,
        patch: Option<String>,
    },
    Delete {
        path: PathBuf,
        expected_rev: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspRenamePlan {
    pub server_name: String,
    pub language: LspLanguage,
    pub ops: Vec<LspWorkspaceFileOp>,
    pub total_edits: usize,
    pub file_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspServerStatusSnapshot {
    pub language: LspLanguage,
    pub server_name: String,
    pub project_root: String,
    pub installed: bool,
    pub state: LspServerState,
    pub last_error: Option<String>,
    pub open_documents: usize,
    pub active_progress_tokens: usize,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspStatusSnapshot {
    pub disabled: bool,
    pub max_servers: usize,
    pub idle_timeout_secs: u64,
    pub servers: Vec<LspServerStatusSnapshot>,
}

#[derive(Debug, Error, serde::Serialize, serde::Deserialize)]
pub enum LspError {
    #[error("LSP integration is disabled via AGYRS_LSP_DISABLE")]
    Disabled,
    #[error("No LSP backend configured for path: {0}")]
    UnsupportedLanguage(String),
    #[error("No usable LSP server found for {language} ({tried})")]
    ServerNotInstalled { language: String, tried: String },
    #[error("Failed to spawn LSP server {server}: {reason}")]
    SpawnFailed { server: String, reason: String },
    #[error("LSP protocol error ({method}): {message}")]
    Protocol { method: String, message: String },
    #[error("LSP server RPC error ({code}): {message}")]
    Rpc { code: i64, message: String },
    #[error("LSP request timed out ({method}) after {timeout_ms}ms")]
    Timeout { method: String, timeout_ms: u64 },
    #[error("Symbol at target position cannot be renamed: {0}")]
    CannotRename(String),
    #[error("Refusing out-of-workspace edit target returned by LSP: {0}")]
    OutOfWorkspace(String),
    #[error("I/O error: {0}")]
    Io(
        #[from]
        #[serde(with = "io_message")]
        std::io::Error,
    ),
}

// IO errors may carry a process-local source. Only their display text crosses the pipe.
mod io_message {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::io;

    pub fn serialize<S: Serializer>(error: &io::Error, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(error)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<io::Error, D::Error> {
        String::deserialize(deserializer).map(io::Error::other)
    }
}

impl LspError {
    pub(crate) fn startup_cancelled() -> Self {
        Self::Io(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "LSP startup cancelled by stop or shutdown",
        ))
    }

    pub(crate) fn clone_for_batch(&self) -> Self {
        match self {
            Self::Disabled => Self::Disabled,
            Self::UnsupportedLanguage(s) => Self::UnsupportedLanguage(s.clone()),
            Self::ServerNotInstalled { language, tried } => Self::ServerNotInstalled {
                language: language.clone(),
                tried: tried.clone(),
            },
            Self::SpawnFailed { server, reason } => Self::SpawnFailed {
                server: server.clone(),
                reason: reason.clone(),
            },
            Self::Protocol { method, message } => Self::Protocol {
                method: method.clone(),
                message: message.clone(),
            },
            Self::Rpc { code, message } => Self::Rpc {
                code: *code,
                message: message.clone(),
            },
            Self::Timeout { method, timeout_ms } => Self::Timeout {
                method: method.clone(),
                timeout_ms: *timeout_ms,
            },
            Self::CannotRename(s) => Self::CannotRename(s.clone()),
            Self::OutOfWorkspace(s) => Self::OutOfWorkspace(s.clone()),
            Self::Io(err) => Self::Io(std::io::Error::new(err.kind(), err.to_string())),
        }
    }
}

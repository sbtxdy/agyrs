//! Tier 4 host, TCP listener, and Restart Manager file-lock diagnostics
//! plus session-scoped probe cancellation tracking.

mod doctor;
mod doctor_probes;
mod pwsh_which;
mod system_checks;
mod tracker;

pub use doctor::{
    DOCTOR_TOOLS, DoctorQuery, DoctorReport, HomeEncodingCheck, JobObjectCheck, PathConversionInfo,
    SearchPathInfo, WhichLookup, WhichShell, WindowsHostChecks, available_tool_names,
    compact_doctor_value, diagnose_host,
};
pub use system_checks::{
    DirectoryLockScan, ExcludedPortFamily, ExcludedPortRange, FileLockOwnerEntry,
    FileLocksDiagnosis, PortListenerEntry, PortListenersDiagnosis, PortListenersTable,
    check_file_lock_path, check_program_name, diagnose_file_locks, diagnose_port_listeners,
    host_error_hint, parse_netsh_excluded_ranges,
};
pub(crate) use system_checks::{
    ListenerFilter, diagnose_filtered_port_listeners, diagnose_path_locks,
};
pub use tracker::DiagnosticsTracker;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Process-level server identity attached to every diagnostic response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerIdentity {
    pub pid: u32,
    pub started_at: String,
    pub entry: String,
    /// Version compiled into the running executable.
    pub package_version: String,
    /// Version declared by the package containing this executable, if installed as a plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_dirty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_profile: Option<String>,
}

fn installed_plugin_version(executable: &Path) -> Option<String> {
    let bin = executable.parent()?;
    if !bin.file_name()?.eq_ignore_ascii_case("bin") {
        return None;
    }
    let root = bin.parent()?;
    for relative in [".codex-plugin/plugin.json", "plugin.json"] {
        let path = root.join(relative);
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        // Read only the small package manifest alongside the actual binary.
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > 64 * 1024 {
            return None;
        }
        #[derive(Deserialize)]
        struct Manifest {
            name: String,
            version: String,
        }
        let manifest: Manifest = serde_json::from_reader(std::io::BufReader::new(file)).ok()?;
        if manifest.name == "agyrs"
            && !manifest.version.is_empty()
            && manifest
                .version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
        {
            return Some(manifest.version);
        }
    }
    None
}

static SERVER_IDENTITY: LazyLock<ServerIdentity> = LazyLock::new(|| {
    let pid = std::process::id();
    let started_dt = crate::win32::process_start_ms(pid)
        .and_then(|ms| i64::try_from(ms).ok())
        .and_then(|ms| Timestamp::from_millisecond(ms).ok())
        .unwrap_or_else(Timestamp::now);
    let started_at = format!("{started_dt:.3}");
    let entry = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| std::env::args().next().unwrap_or_default());
    let git_sha = (crate::shared::BUILD_GIT_SHA != "unknown")
        .then(|| crate::shared::BUILD_GIT_SHA.to_string());
    let build_profile = (crate::shared::BUILD_PROFILE != "unknown")
        .then(|| crate::shared::BUILD_PROFILE.to_string());
    ServerIdentity {
        pid,
        started_at,
        plugin_version: installed_plugin_version(Path::new(&entry)),
        entry,
        package_version: crate::shared::PACKAGE_VERSION.to_string(),
        git_sha,
        git_dirty: crate::shared::build_git_dirty_bool(),
        build_profile,
    }
});

impl ServerIdentity {
    /// Returns the process-wide cached [`ServerIdentity`].
    pub fn current() -> &'static Self {
        &SERVER_IDENTITY
    }
}

impl Default for ServerIdentity {
    fn default() -> Self {
        server_identity()
    }
}

/// Returns a cloned snapshot of the current process's [`ServerIdentity`].
pub fn server_identity() -> ServerIdentity {
    ServerIdentity::current().clone()
}

pub(crate) enum BlockingOutcome<T> {
    Done(Result<T, tokio::task::JoinError>),
    Cancelled,
    TimedOut,
}

/// Run a blocking closure on Tokio's blocking pool with biased cancellation and optional timeout.
pub(crate) async fn run_blocking_cancellable<T, F>(
    cancel: &CancellationToken,
    timeout: Option<Duration>,
    f: F,
) -> BlockingOutcome<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if cancel.is_cancelled() {
        return BlockingOutcome::Cancelled;
    }
    let mut handle = tokio::task::spawn_blocking(f);
    match timeout {
        Some(limit) => tokio::select! {
            biased;
            () = cancel.cancelled() => BlockingOutcome::Cancelled,
            res = &mut handle => BlockingOutcome::Done(res),
            () = tokio::time::sleep(limit) => BlockingOutcome::TimedOut,
        },
        None => tokio::select! {
            biased;
            () = cancel.cancelled() => BlockingOutcome::Cancelled,
            res = &mut handle => BlockingOutcome::Done(res),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_installed_package_independently_of_binary_version() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let codex = root.join(".codex-plugin");
        std::fs::create_dir_all(&codex).unwrap();
        let exe = root.join("bin/agyrs.exe");
        assert_eq!(installed_plugin_version(&exe), None);
        std::fs::write(
            root.join("plugin.json"),
            r#"{"name":"agyrs","version":"1.2.3"}"#,
        )
        .unwrap();
        assert_eq!(installed_plugin_version(&exe).as_deref(), Some("1.2.3"));
        std::fs::write(
            codex.join("plugin.json"),
            r#"{"name":"agyrs","version":"4.0.4"}"#,
        )
        .unwrap();
        assert_eq!(installed_plugin_version(&exe).as_deref(), Some("4.0.4"));
        assert_eq!(
            installed_plugin_version(&root.join("debug/agyrs.exe")),
            None
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn server_identity_is_stable_and_populated() {
        let a = server_identity();
        let b = ServerIdentity::current();
        assert_eq!(a, *b);
        assert_eq!(a.pid, std::process::id());
        assert_eq!(a.package_version, crate::shared::PACKAGE_VERSION);
        assert!(!a.entry.is_empty());
        assert!(a.started_at.parse::<Timestamp>().is_ok());

        let json = serde_json::to_value(&a).unwrap();
        assert_eq!(json["pid"], a.pid);
        assert_eq!(json["started_at"], a.started_at);
        assert_eq!(json["entry"], a.entry);
        assert_eq!(json["package_version"], a.package_version);
        assert_eq!(
            json.get("build_profile")
                .and_then(serde_json::Value::as_str),
            a.build_profile.as_deref()
        );
    }
}

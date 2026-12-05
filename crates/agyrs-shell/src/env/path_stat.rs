//! Network/UNC path classification and coalesced async metadata probes.

pub use crate::shared::win_path::is_network_path;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Errors returned by [`shared_stat_info`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StatError {
    #[error("filesystem metadata probe timed out")]
    Timeout,
    #[error("filesystem metadata probe cancelled")]
    Cancelled,
    #[error("filesystem metadata probe failed ({kind:?}): {message}")]
    Io {
        kind: io::ErrorKind,
        message: String,
    },
}

/// Lightweight cloneable summary of [`std::fs::Metadata`] shared across concurrent waiters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathKindInfo {
    pub is_file: bool,
    pub is_dir: bool,
    pub len: u64,
}

impl From<&std::fs::Metadata> for PathKindInfo {
    fn from(meta: &std::fs::Metadata) -> Self {
        Self {
            is_file: meta.is_file(),
            is_dir: meta.is_dir(),
            len: meta.len(),
        }
    }
}

/// Extract the filesystem root (`C:\`, `\\server\share\`, `\\?\UNC\server\share\`, `/`, etc.).
pub fn filesystem_root(path: &str) -> String {
    if is_network_path(path) {
        let normalized = path.replace('/', "\\");
        if let Some(share) = extract_unc_root(&normalized) {
            return share;
        }
    }
    let bytes = path.as_bytes();
    // Extended local drive root: `\\?\C:\...`
    if bytes.len() >= 7
        && (bytes[0] == b'\\' || bytes[0] == b'/')
        && (bytes[1] == b'\\' || bytes[1] == b'/')
        && (bytes[2] == b'?' || bytes[2] == b'.')
        && (bytes[3] == b'\\' || bytes[3] == b'/')
        && bytes[4].is_ascii_alphabetic()
        && bytes[5] == b':'
        && (bytes[6] == b'\\' || bytes[6] == b'/')
    {
        let drive = (bytes[4] as char).to_ascii_uppercase();
        return format!(r"\\?\{drive}:\");
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        if matches!(bytes.get(2), Some(b'\\' | b'/')) {
            return format!(r"{drive}:\");
        }
        return format!("{drive}:");
    }
    if bytes.first() == Some(&b'/') {
        return "/".to_string();
    }
    if bytes.first() == Some(&b'\\') {
        return "\\".to_string();
    }
    String::new()
}

fn extract_unc_root(normalized_backslash: &str) -> Option<String> {
    let rest = normalized_backslash.strip_prefix(r"\\")?;
    let (prefix, after_prefix) = if let Some(after_dev) = rest
        .strip_prefix(r"?\")
        .or_else(|| rest.strip_prefix(r".\"))
    {
        if after_dev.len() >= 4
            && after_dev[..3].eq_ignore_ascii_case("UNC")
            && after_dev.as_bytes()[3] == b'\\'
        {
            (format!(r"\\{}\UNC\", &rest[..1]), &after_dev[4..])
        } else {
            return None;
        }
    } else {
        (r"\\".to_string(), rest)
    };
    let mut segs = after_prefix.split('\\').filter(|s| !s.is_empty());
    let server = segs.next()?;
    let share = segs.next()?;
    Some(format!(r"{prefix}{server}\{share}\"))
}

fn stat_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase()
}

#[derive(Debug)]
enum RawStatOutcome {
    Found(PathKindInfo),
    NotFound,
    Io {
        kind: io::ErrorKind,
        message: String,
    },
}

type InFlightEntry = watch::Receiver<Option<Arc<RawStatOutcome>>>;

struct InFlightGuard {
    key: String,
    map: &'static Mutex<HashMap<String, Arc<InFlightEntry>>>,
    entry: Arc<InFlightEntry>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.map.lock();
        if guard
            .get(&self.key)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.entry))
        {
            guard.remove(&self.key);
        }
    }
}

static PENDING_STATS: LazyLock<Mutex<HashMap<String, Arc<InFlightEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn get_or_spawn_stat(key: String, path: PathBuf) -> Arc<InFlightEntry> {
    let mut map = PENDING_STATS.lock();
    if let Some(existing) = map.get(&key) {
        return Arc::clone(existing);
    }
    let (done_tx, done_rx) = watch::channel(None);
    let entry = Arc::new(done_rx);
    map.insert(key.clone(), Arc::clone(&entry));
    drop(map);

    let worker_entry = Arc::clone(&entry);
    tokio::task::spawn_blocking(move || {
        let _guard = InFlightGuard {
            key,
            map: &PENDING_STATS,
            entry: worker_entry,
        };
        let result = match std::fs::metadata(&path) {
            Ok(meta) => RawStatOutcome::Found(PathKindInfo::from(&meta)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => RawStatOutcome::NotFound,
            Err(err) => RawStatOutcome::Io {
                kind: err.kind(),
                message: err.to_string(),
            },
        };
        let _ = done_tx.send(Some(Arc::new(result)));
    });

    entry
}

async fn wait_entry(
    entry: &InFlightEntry,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Arc<RawStatOutcome>, StatError> {
    if cancel.is_cancelled() {
        return Err(StatError::Cancelled);
    }
    let mut rx = entry.clone();
    if let Some(outcome) = rx.borrow().clone() {
        return Ok(outcome);
    }
    if timeout.is_zero() {
        return Err(StatError::Timeout);
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(StatError::Cancelled),
        wait_res = rx.wait_for(Option::is_some) => match wait_res {
            Ok(guard) => Ok(guard.clone().expect("wait_for guaranteed Some")),
            Err(_) => Err(StatError::Io {
                kind: io::ErrorKind::Other,
                message: "in-flight stat task aborted before publishing a result".to_string(),
            }),
        },
        () = tokio::time::sleep(timeout) => Err(StatError::Timeout),
    }
}

/// Process-wide coalesced metadata summary probe (zero extra syscall for concurrent waiters).
pub async fn shared_stat_info(
    path: PathBuf,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Option<PathKindInfo>, StatError> {
    if cancel.is_cancelled() {
        return Err(StatError::Cancelled);
    }
    let entry = get_or_spawn_stat(stat_key(&path), path);
    match wait_entry(&entry, timeout, &cancel).await?.as_ref() {
        RawStatOutcome::Found(info) => Ok(Some(*info)),
        RawStatOutcome::NotFound => Ok(None),
        RawStatOutcome::Io { kind, message } => Err(StatError::Io {
            kind: *kind,
            message: message.clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn classifies_network_and_local_paths() {
        assert!(is_network_path(r"\\server\share"));
        assert!(is_network_path(r"\\server\share\dir\file.txt"));
        assert!(is_network_path("//server/share/sub"));
        assert!(is_network_path(r"\\?\UNC\server\share"));
        assert!(is_network_path(r"\\.\unc\Server\Share\path"));

        assert!(!is_network_path(r"\\?\C:\Users\demo"));
        assert!(!is_network_path(r"\\.\C:\Users\demo"));
        assert!(!is_network_path(r"\\.\pipe\agyrs-shell"));
        assert!(!is_network_path(r"C:\Users\demo"));
        assert!(!is_network_path("/mnt/c/Users"));
        assert!(!is_network_path(r"\\\triple"));
        assert!(!is_network_path("///triple"));
        assert!(!is_network_path(""));
    }

    #[tokio::test]
    async fn shared_stat_handles_existing_missing_and_cancelled() {
        let dir = std::env::temp_dir().join(format!("gitbash-stat-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.txt");
        std::fs::write(&file, b"hello").unwrap();

        let cancel = CancellationToken::new();
        let info = shared_stat_info(file.clone(), Duration::from_secs(2), cancel.clone())
            .await
            .unwrap()
            .expect("existing file should return metadata summary");
        assert!(info.is_file);
        assert_eq!(info.len, 5);

        let missing = shared_stat_info(
            dir.join("missing.txt"),
            Duration::from_secs(2),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(missing.is_none());

        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        let err = shared_stat_info(file.clone(), Duration::from_secs(2), pre_cancelled)
            .await
            .unwrap_err();
        assert_eq!(err, StatError::Cancelled);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_waiters_respect_individual_cancel_and_timeout_without_breaking_peers() {
        // Test the in-flight synchronization primitive directly with a controlled gate.
        let calls = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = watch::channel(None);
        let entry = Arc::new(done_rx);

        let cancel_a = CancellationToken::new();
        let cancel_b = CancellationToken::new();
        let cancel_c = CancellationToken::new();

        let entry_a = Arc::clone(&entry);
        let entry_b = Arc::clone(&entry);
        let entry_c = Arc::clone(&entry);

        let cancel_a_task = cancel_a.clone();
        let waiter_a = tokio::spawn(async move {
            wait_entry(&entry_a, Duration::from_secs(5), &cancel_a_task).await
        });
        let waiter_b = tokio::spawn(async move {
            wait_entry(&entry_b, Duration::from_millis(25), &cancel_b).await
        });
        let waiter_c =
            tokio::spawn(
                async move { wait_entry(&entry_c, Duration::from_secs(5), &cancel_c).await },
            );

        // Cancel waiter A while B times out and C waits for completion.
        tokio::time::sleep(Duration::from_millis(5)).await;
        cancel_a.cancel();
        assert_eq!(waiter_a.await.unwrap().unwrap_err(), StatError::Cancelled);
        assert_eq!(waiter_b.await.unwrap().unwrap_err(), StatError::Timeout);

        calls.fetch_add(1, Ordering::SeqCst);
        let _ = done_tx.send(Some(Arc::new(RawStatOutcome::NotFound)));

        assert!(matches!(
            waiter_c.await.unwrap().unwrap().as_ref(),
            RawStatOutcome::NotFound
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

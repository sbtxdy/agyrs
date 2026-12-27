//! Exclusive Windows named-pipe mutex backed by `FILE_FLAG_FIRST_PIPE_INSTANCE`.
//!
//! The OS kernel automatically destroys the pipe instance when the owning handle closes
//! (including on abnormal process termination), leaving zero stale lock files on disk.

use std::io;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};

use super::handle::{OwnedHandle, last_os_error, to_wide_null};
use super::pipe_security::PipeSecurity;

/// Error returned by [`with_named_pipe_lock`].
#[derive(Debug, thiserror::Error)]
pub enum NamedPipeLockError<E> {
    /// Failed to acquire the exclusive named pipe within `wait_deadline`.
    #[error("timed out waiting for named pipe lock")]
    Timeout,
    /// An OS-level error occurred while creating or validating the named pipe.
    #[error("named pipe lock I/O error: {0}")]
    Io(#[source] io::Error),
    /// The lock was acquired, and the caller-supplied closure returned an error.
    #[error("{0}")]
    Inner(#[source] E),
}

/// Computes the canonical Windows named pipe path `\\.\pipe\{prefix}{sha256_hex_32}`.
pub(crate) fn named_pipe_path(prefix: &str, key: &str) -> String {
    use std::fmt::Write as _;

    let digest = Sha256::digest(key.as_bytes());
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!(r"\\.\pipe\{prefix}{hex}")
}

fn try_acquire_pipe(wide_name: &[u16], security: &PipeSecurity) -> io::Result<OwnedHandle> {
    // SAFETY: The NUL-terminated name and descriptor outlive this synchronous call.
    let raw = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            0,
            0,
            0,
            &security.attributes(),
        )
    };
    // SAFETY: Ownership of a newly created pipe instance transfers exclusively to `OwnedHandle`.
    unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)
}

/// Runs `f` while holding an exclusive Windows named-pipe lock identified by `(prefix, key)`.
///
/// Uses `CreateNamedPipeW` with `PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE`. Contention
/// (`ERROR_ACCESS_DENIED` or `ERROR_PIPE_BUSY`) is retried every `retry_delay` until `wait_deadline`
/// expires. The pipe handle is released deterministically via RAII `Drop` when `f` returns or unwinds.
pub fn with_named_pipe_lock<T, E, F>(
    prefix: &str,
    key: &str,
    wait_deadline: Duration,
    retry_delay: Duration,
    f: F,
) -> Result<T, NamedPipeLockError<E>>
where
    F: FnOnce() -> Result<T, E>,
{
    let pipe_name = named_pipe_path(prefix, key);
    let wide_name = to_wide_null(&pipe_name);
    // Resolve security outside the retry loop. An access denial during token lookup
    // or descriptor creation is an I/O failure, never evidence of contention.
    let security = PipeSecurity::current_user().map_err(NamedPipeLockError::Io)?;
    let deadline = Instant::now() + wait_deadline;

    let guard = loop {
        match try_acquire_pipe(&wide_name, &security) {
            Ok(handle) => break handle,
            Err(err)
                if err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                    || err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) =>
            {
                let now = Instant::now();
                if wait_deadline.is_zero() || now >= deadline {
                    return Err(NamedPipeLockError::Timeout);
                }
                let remaining = deadline.saturating_duration_since(now);
                if retry_delay.is_zero() {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(retry_delay.min(remaining));
                }
            }
            Err(err) => return Err(NamedPipeLockError::Io(err)),
        }
    };

    let result = f();
    drop(guard);
    result.map_err(NamedPipeLockError::Inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_pipe_is_user_only_and_non_inheritable() {
        let name = named_pipe_path("agyrs-shell-test-", &uuid::Uuid::new_v4().to_string());
        let security = PipeSecurity::current_user().expect("lock descriptor");
        let pipe = try_acquire_pipe(&to_wide_null(&name), &security).expect("acquire lock");
        super::super::pipe_security::assert_user_only(pipe);
    }

    #[test]
    fn named_pipe_path_uses_32_char_sha256_prefix() {
        let path = named_pipe_path("agyrs-shell-lock-", "sample-key");
        assert!(path.starts_with(r"\\.\pipe\agyrs-shell-lock-"));
        let suffix = path.strip_prefix(r"\\.\pipe\agyrs-shell-lock-").unwrap();
        assert_eq!(suffix.len(), 32);
        assert!(
            suffix
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(path, named_pipe_path("agyrs-shell-lock-", "sample-key"));
        assert_ne!(path, named_pipe_path("agyrs-shell-lock-", "other-key"));
    }

    #[test]
    fn named_pipe_lock_enforces_mutual_exclusion_and_releases_on_drop() {
        use std::sync::{Arc, Barrier};

        let key = format!("test-lock-{}", uuid::Uuid::new_v4());
        let val = with_named_pipe_lock::<_, &str, _>(
            "agyrs-shell-test-",
            &key,
            Duration::from_millis(200),
            Duration::from_millis(10),
            || Ok(42),
        )
        .expect("initial lock acquisition should succeed");
        assert_eq!(val, 42);

        // Inner error propagates and still releases the lock.
        let inner_err = with_named_pipe_lock::<(), _, _>(
            "agyrs-shell-test-",
            &key,
            Duration::from_millis(200),
            Duration::from_millis(10),
            || Err("inner failure"),
        )
        .expect_err("inner error should propagate");
        assert!(matches!(
            inner_err,
            NamedPipeLockError::Inner("inner failure")
        ));
        assert_eq!(inner_err.to_string(), "inner failure");

        // Contention: zero deadline times out immediately; generous deadline waits and acquires.
        let acquired_barrier = Arc::new(Barrier::new(2));
        let b_clone = Arc::clone(&acquired_barrier);
        let key_holder = key.clone();
        let holder = std::thread::spawn(move || {
            with_named_pipe_lock::<_, io::Error, _>(
                "agyrs-shell-test-",
                &key_holder,
                Duration::from_millis(500),
                Duration::from_millis(10),
                || {
                    b_clone.wait();
                    std::thread::sleep(Duration::from_millis(120));
                    Ok(())
                },
            )
            .expect("holder should acquire lock");
        });

        acquired_barrier.wait();
        let timeout_res = with_named_pipe_lock::<(), io::Error, _>(
            "agyrs-shell-test-",
            &key,
            Duration::ZERO,
            Duration::from_millis(10),
            || Ok(()),
        );
        assert!(matches!(timeout_res, Err(NamedPipeLockError::Timeout)));

        let waited_res = with_named_pipe_lock::<_, io::Error, _>(
            "agyrs-shell-test-",
            &key,
            Duration::from_secs(2),
            Duration::from_millis(15),
            || Ok("acquired-after-wait"),
        );
        assert_eq!(waited_res.unwrap(), "acquired-after-wait");
        holder.join().unwrap();
    }
}

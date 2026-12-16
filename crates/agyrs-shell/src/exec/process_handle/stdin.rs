//! One-shot delivery and the opt-in interactive stdin pipe.
//!
//! Only live interactive writers push bytes. No pending OS operation can
//! deliver more input after a timeout or a drop.

use super::ProcessHandle;
use crate::shared::error_code::ErrorCode;
use parking_lot::Mutex;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::time::Duration;
use tokio::sync::{Mutex as Fifo, MutexGuard};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const STDIN_WRITE_CHUNK_BYTES: usize = 64 * 1024;

pub(super) fn write_stdin_and_close(mut file: File, bytes: Vec<u8>) {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let end = (offset + STDIN_WRITE_CHUNK_BYTES).min(bytes.len());
        match file.write(&bytes[offset..end]) {
            Ok(0) => break,
            Ok(n) => offset += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            // Child may exit early (e.g. syntax error or `head -n 1`) -> swallow BrokenPipe cleanly.
            Err(_) => break,
        }
    }
    let _ = file.flush();
    drop(file);
}

pub(super) struct InteractiveStdin {
    // Serialize entire requests. Exit notification only takes the short pipe
    // lock and can therefore close stdin even while the writer is backpressured.
    order: Fifo<()>,
    pipe: Mutex<Option<File>>,
    closed: CancellationToken,
}

impl InteractiveStdin {
    pub(super) fn new(pipe: File) -> Self {
        Self {
            order: Fifo::new(()),
            pipe: Mutex::new(Some(pipe)),
            closed: CancellationToken::new(),
        }
    }

    // An interrupted writer may drop after stop has been committed. In
    // that case the stop path owns the pipe until exit or the last stop fails.
    fn close_writer(&self) {
        let mut pipe = self.pipe.lock();
        if !self.closed.is_cancelled() {
            self.closed.cancel();
            pipe.take();
        }
    }
}

impl ProcessHandle {
    /// None for non-interactive commands. True means the writer is permanently closed.
    pub(crate) fn stdin_closed(&self) -> Option<bool> {
        self.interactive_stdin
            .as_ref()
            .map(|s| s.closed.is_cancelled())
    }

    /// Seal the writer under the same lock as each nonblocking write. Keep
    /// the pipe open while a stop is pending. Early EOF could end the child
    /// before the stop worker runs and mask a timeout as a natural exit.
    pub(super) fn seal_interactive_stdin(&self) {
        if let Some(input) = &self.interactive_stdin {
            let _pipe = input.pipe.lock();
            input.closed.cancel();
        }
    }

    pub(super) fn close_interactive_stdin(&self) {
        if let Some(input) = &self.interactive_stdin {
            let mut pipe = input.pipe.lock();
            input.closed.cancel();
            pipe.take();
        }
    }

    pub(crate) fn stdin_writer(&self) -> Option<StdinWriter<'_>> {
        self.interactive_stdin.as_ref().map(|input| StdinWriter {
            input,
            ticket: None,
            written: 0,
            complete: false,
        })
    }
}

pub(crate) struct StdinWriter<'a> {
    input: &'a InteractiveStdin,
    ticket: Option<MutexGuard<'a, ()>>,
    written: usize,
    complete: bool,
}

impl Drop for StdinWriter<'_> {
    fn drop(&mut self) {
        // A truncated application frame must never run into the next write,
        // even when the task is dropped before reporting its partial result.
        if self.written > 0 && !self.complete {
            self.input.close_writer();
        }
    }
}

impl StdinWriter<'_> {
    /// Claim first position before publishing a job with initial input. A
    /// concurrent job_list followed by job_write cannot overtake job_start.
    pub(crate) fn reserve_initial(&mut self) {
        self.ticket = Some(self.input.order.try_lock().expect("unpublished stdin"));
    }

    pub(crate) async fn send(
        mut self,
        text: &str,
        close: bool,
        timeout_ms: u64,
        cancel: &CancellationToken,
        shutdown: &CancellationToken,
    ) -> Result<usize, (ErrorCode, usize)> {
        let closed = &self.input.closed;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let result = tokio::select! {
            biased;
            () = shutdown.cancelled() => Err(ErrorCode::ServerClosed),
            () = cancel.cancelled() => Err(ErrorCode::ExecCancelled),
            () = closed.cancelled() => Err(ErrorCode::JobStdinClosed),
            () = tokio::time::sleep_until(deadline) => Err(ErrorCode::JobWriteTimeout),
            sent = self.deliver(text.as_bytes(), close, deadline) => sent,
        };
        self.complete = result.is_ok();
        result
            .map(|()| self.written)
            .map_err(|code| (code, self.written))
    }

    async fn deliver(
        &mut self,
        bytes: &[u8],
        close: bool,
        deadline: Instant,
    ) -> Result<(), ErrorCode> {
        if self.ticket.is_none() {
            self.ticket = Some(self.input.order.lock().await);
        }
        let mut backoff_ms = 1;
        loop {
            if Instant::now() >= deadline {
                return Err(ErrorCode::JobWriteTimeout);
            }
            let write = {
                let mut slot = self.input.pipe.lock();
                if self.input.closed.is_cancelled() {
                    return Err(ErrorCode::JobStdinClosed);
                }
                let pipe = slot.as_mut().ok_or(ErrorCode::JobStdinClosed)?;
                if self.written == bytes.len() {
                    // EOF-only request. There must be an open pipe to close.
                    slot.take();
                    self.input.closed.cancel();
                    return Ok(());
                }
                let end = (self.written + STDIN_WRITE_CHUNK_BYTES).min(bytes.len());
                pipe.write(&bytes[self.written..end])
            };
            match write {
                Ok(0) => {}
                Ok(n) => {
                    self.written += n;
                    if self.written == bytes.len() {
                        if close {
                            self.input.close_writer();
                        }
                        return Ok(());
                    }
                    backoff_ms = 1;
                    tokio::task::yield_now().await;
                    continue;
                }
                Err(err)
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(err) => {
                    self.input.close_writer();
                    return Err(if err.kind() == ErrorKind::BrokenPipe {
                        ErrorCode::JobStdinClosed
                    } else {
                        ErrorCode::JobWriteFailed
                    });
                }
            }
            // The synchronous, nonblocking pipe is full. Back off only while
            // this request is active. Cancellation/exit wakes the outer select.
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = (backoff_ms * 2).min(16);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{FailureHintSettings, ProcessHandleArgs, Runtime, StreamEncoding};
    use super::*;
    use crate::win32::{SpawnSpec, spawn_process};

    #[tokio::test]
    async fn only_latest_failed_stop_releases_stdin_and_preserves_failure_after_eof() {
        let cwd = std::env::temp_dir();
        let spawned = spawn_process(&SpawnSpec {
            executable: crate::env::system_tool(&["findstr.exe"]),
            args: vec!["needle".into()],
            cwd: cwd.clone(),
            env: Vec::new(),
            has_stdin: true,
            merge_stderr: true,
            use_job: true,
        })
        .unwrap();
        let handle = ProcessHandle::from_spawned_with_hints(
            ProcessHandleArgs {
                spawned,
                runtime: Runtime::Native,
                cwd,
                merge_stderr: true,
                stdout_encoding: StreamEncoding::Auto,
                stderr_encoding: StreamEncoding::Auto,
                strip_ansi: true,
                spill_dir: None,
                stdout_tap: None,
                stderr_tap: None,
                stdin_bytes: None,
                temp_script: None,
            },
            FailureHintSettings::default(),
            true,
        )
        .unwrap();
        let cancel = CancellationToken::new();
        handle
            .stdin_writer()
            .unwrap()
            .send("needle\r\n", false, 5_000, &cancel, &cancel)
            .await
            .unwrap();

        let input = handle.interactive_stdin.as_ref().unwrap();
        handle.prepare_stop();
        handle.prepare_stop();
        handle.simulate_kill_failure_for_test();
        assert!(handle.is_kill_pending());
        assert!(!handle.kill_failed());
        assert_eq!(handle.stdin_closed(), Some(true));
        assert!(
            input.pipe.lock().is_some(),
            "a later stop still owns the pipe"
        );

        handle.simulate_kill_failure_for_test();
        let released = input.pipe.lock().is_none();
        if !released {
            // A regression must not leave the real child waiting for this test.
            handle.close_interactive_stdin();
        }
        let snap = tokio::time::timeout(Duration::from_secs(5), handle.wait_settled())
            .await
            .expect("findstr exits on EOF");
        assert!(released, "last failed stop must send EOF");
        assert_eq!(snap.exit_code, 0);
        assert!(snap.kill_failed);
        assert_eq!(snap.killed_by, None);
        assert!(!snap.timed_out);
    }
}

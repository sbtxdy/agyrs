//! One-shot stdin delivery for child processes.

use std::fs::File;
use std::io::Write;

const STDIN_WRITE_CHUNK_BYTES: usize = 64 * 1024;

/// Write the complete one-shot stdin payload and close the pipe.
///
/// A child may exit before consuming all input. The pipe is intentionally
/// best-effort in that case because the process result remains authoritative.
pub(super) fn write_stdin_and_close(mut file: File, bytes: Vec<u8>) {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let end = (offset + STDIN_WRITE_CHUNK_BYTES).min(bytes.len());
        match file.write(&bytes[offset..end]) {
            Ok(0) => break,
            Ok(n) => offset += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = file.flush();
}

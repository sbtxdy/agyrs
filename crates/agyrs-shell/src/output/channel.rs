//! Thread-safe live output channel retaining a 512 KiB in-memory head, a circular
//! tail ring, and an optional capped disk spill file with async change notification.

mod read_state;

pub(super) use read_state::ChannelReadState;

use crate::output::ansi::has_ansi_start_bytes;
use crate::output::encoding::StreamEncoding;
use crate::output::spill::{SpillReader, SpillSink, spill_root_dir};
use crate::output::tail_ring::{DEFAULT_TAIL_RING_CAPACITY, TailRing};
use crate::shared::limits::{CHANNEL_MEMORY_CAP_BYTES, SPILL_CAP_BYTES};
use parking_lot::{Mutex, MutexGuard};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tokio::sync::Notify;

static OUTPUT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

type RawByteTapFn = dyn Fn(&[u8]) + Send + Sync;

/// Optional streaming raw-byte tap invoked for every non-empty chunk accepted by an
/// [`OutputChannel`], before memory/spill caps apply.
#[derive(Clone)]
pub struct RawByteTap(Arc<RawByteTapFn>);

impl RawByteTap {
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&[u8]) + Send + Sync + 'static,
    {
        Self(Arc::new(f))
    }

    pub(crate) fn on_chunk(&self, chunk: &[u8]) {
        (self.0)(chunk);
    }
}

impl std::fmt::Debug for RawByteTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RawByteTap(..)")
    }
}

/// Configuration options for creating an `OutputChannel`.
#[derive(Debug, Clone)]
pub struct ChannelConfig {
    pub encoding: StreamEncoding,
    pub strip_ansi: bool,
    pub memory_cap: usize,
    pub tail_capacity: usize,
    pub spill_cap: u64,
    pub spill_dir: Option<PathBuf>,
    pub raw_tap: Option<RawByteTap>,
}

impl Default for ChannelConfig {
    fn default() -> Self {
        Self {
            encoding: StreamEncoding::Auto,
            strip_ansi: true,
            memory_cap: CHANNEL_MEMORY_CAP_BYTES,
            tail_capacity: DEFAULT_TAIL_RING_CAPACITY,
            spill_cap: SPILL_CAP_BYTES,
            spill_dir: None,
            raw_tap: None,
        }
    }
}

#[derive(Debug)]
struct ChannelInner {
    memory: Vec<u8>,
    // The retained head may hold only one byte. Keep a signature across split pushes,
    // spill and ring wrap, independently for each stream and for later auto overrides.
    prefix: [u8; 4],
    tail_ring: TailRing,
    spill_path: Option<PathBuf>,
    spill_bytes_written: u64,
    spill_truncated: bool,
    spill_opening: bool,
    spill_write_error: Option<String>,
    spill_read_error: Option<String>,
    active_readers: usize,
    spill_retired: bool,
    total_bytes: u64,
    head_truncated: bool,
    finished: bool,
    reached_eof: bool,
    last_output_at: Option<Instant>,
    last_sequence: u64,
    first_ansi_offset: Option<u64>,
    has_cr_or_backspace: bool,
}

impl ChannelInner {
    fn resolve_encoding(&self, requested: StreamEncoding) -> StreamEncoding {
        let len = self.total_bytes.min(self.prefix.len() as u64) as usize;
        requested.resolve_bom(&self.prefix[..len])
    }

    // Borrow the locked sink through publication. A detached snapshot could overwrite a
    // newer writer's watermark, truncation flag or error after releasing `spill`.
    fn apply_spill_meta(&mut self, sink: &SpillSink) {
        self.spill_bytes_written = sink.bytes_written();
        self.spill_truncated = sink.is_truncated();
        self.spill_opening = false;
        if let Some(error) = sink.error() {
            self.spill_write_error = Some(error.to_owned());
        }
    }
}

#[derive(Debug)]
struct ChannelShared {
    encoding: StreamEncoding,
    strip_ansi: bool,
    memory_cap: usize,
    spill_cap: u64,
    spill_dir: Option<PathBuf>,
    /// Disk spill sink guarded by its own mutex so readers querying `inner` never block on disk I/O.
    /// Global lock order: always acquire `spill` before `inner`, never `spill` while holding `inner`.
    spill: Mutex<Option<SpillSink>>,
    inner: Mutex<ChannelInner>,
    total_bytes: AtomicU64,
    notify: Arc<Notify>,
    raw_tap: Option<RawByteTap>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InMemoryPush {
    Finished,
    Appended,
    NeedsSpill,
}

/// Thread-safe, cheaply cloneable live output channel for stdout or stderr.
#[derive(Debug, Clone)]
pub struct OutputChannel {
    shared: Arc<ChannelShared>,
}

/// Pins the backing file across every open, metadata check and page fit in one log request.
#[derive(Debug)]
pub(crate) struct SpillReadLease(OutputChannel);

impl Drop for SpillReadLease {
    fn drop(&mut self) {
        let mut inner = self.0.lock();
        inner.active_readers -= 1;
        if inner.active_readers == 0 && inner.spill_retired {
            drop(inner);
            self.0.unlink_spill();
        }
    }
}

impl OutputChannel {
    pub fn new(encoding: StreamEncoding, strip_ansi: bool) -> Self {
        Self::with_config(ChannelConfig {
            encoding,
            strip_ansi,
            ..ChannelConfig::default()
        })
    }

    pub fn with_config(config: ChannelConfig) -> Self {
        let memory_cap = config.memory_cap.max(1);
        let raw_tap = config.raw_tap;
        let inner = ChannelInner {
            memory: Vec::new(),
            prefix: [0; 4],
            tail_ring: TailRing::new(config.tail_capacity),
            spill_path: None,
            spill_bytes_written: 0,
            spill_truncated: false,
            spill_opening: false,
            spill_write_error: None,
            spill_read_error: None,
            active_readers: 0,
            spill_retired: false,
            total_bytes: 0,
            head_truncated: false,
            finished: false,
            reached_eof: false,
            last_output_at: None,
            last_sequence: 0,
            first_ansi_offset: None,
            has_cr_or_backspace: false,
        };
        Self {
            shared: Arc::new(ChannelShared {
                encoding: config.encoding,
                strip_ansi: config.strip_ansi,
                memory_cap,
                spill_cap: config.spill_cap,
                spill_dir: config.spill_dir,
                spill: Mutex::new(None),
                inner: Mutex::new(inner),
                total_bytes: AtomicU64::new(0),
                notify: Arc::new(Notify::new()),
                raw_tap,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ChannelInner> {
        self.shared.inner.lock()
    }

    fn lock_spill(&self) -> MutexGuard<'_, Option<SpillSink>> {
        self.shared.spill.lock()
    }

    fn record_chunk_arrival(&self, inner: &mut ChannelInner, chunk: &[u8]) {
        if inner.total_bytes < inner.prefix.len() as u64 {
            let start = inner.total_bytes as usize;
            let count = chunk.len().min(inner.prefix.len() - start);
            inner.prefix[start..start + count].copy_from_slice(&chunk[..count]);
        }
        inner.last_output_at = Some(Instant::now());
        inner.last_sequence = OUTPUT_SEQUENCE.fetch_add(1, Ordering::SeqCst) + 1;
        if !inner.has_cr_or_backspace {
            inner.has_cr_or_backspace = memchr::memchr2(b'\r', 0x08, chunk).is_some();
        }
        let received = inner.total_bytes.saturating_add(chunk.len() as u64);
        let prefix_len = received.min(inner.prefix.len() as u64) as usize;
        let encoding = self
            .shared
            .encoding
            .resolve_bom(&inner.prefix[..prefix_len]);
        if inner.first_ansi_offset.is_none()
            && has_ansi_start_bytes(chunk, encoding, inner.total_bytes)
        {
            inner.first_ansi_offset = Some(inner.total_bytes.saturating_sub(1));
        }
    }

    fn try_append_in_memory_only(&self, chunk: &[u8]) -> InMemoryPush {
        let mut inner = self.lock();
        if inner.finished || inner.spill_retired {
            return InMemoryPush::Finished;
        }
        if !inner.head_truncated
            && inner.memory.len().saturating_add(chunk.len()) <= self.shared.memory_cap
        {
            self.record_chunk_arrival(&mut inner, chunk);
            inner.memory.extend_from_slice(chunk);
            inner.total_bytes = inner.total_bytes.saturating_add(chunk.len() as u64);
            self.shared
                .total_bytes
                .store(inner.total_bytes, Ordering::Release);
            drop(inner);
            return InMemoryPush::Appended;
        }
        InMemoryPush::NeedsSpill
    }

    /// Attempt to append `chunk` strictly into the in-memory head without touching disk spill
    /// or blocking on `spill` / `raw_tap` callbacks.
    ///
    /// Returns `true` if the chunk was accepted (or empty / finished / retired), or `false` when
    /// caller must offload to `push()` on a blocking worker (spill transition, already spilled,
    /// or `raw_tap` configured).
    pub fn try_push_in_memory(&self, chunk: &[u8]) -> bool {
        if chunk.is_empty() {
            return true;
        }
        if self.shared.raw_tap.is_some() {
            return false;
        }
        match self.try_append_in_memory_only(chunk) {
            InMemoryPush::Finished => true,
            InMemoryPush::Appended => {
                self.shared.notify.notify_waiters();
                true
            }
            InMemoryPush::NeedsSpill => false,
        }
    }

    /// Push raw bytes from the child process pipe.
    /// Empty chunks do not advance `last_output_at` or the global arrival sequence.
    pub fn push(&self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        // Fast in-memory path: stays entirely under `inner` without touching the disk spill mutex.
        match self.try_append_in_memory_only(chunk) {
            InMemoryPush::Finished => return,
            InMemoryPush::Appended => {
                if let Some(ref tap) = self.shared.raw_tap {
                    tap.on_chunk(chunk);
                }
                self.shared.notify.notify_waiters();
                return;
            }
            InMemoryPush::NeedsSpill => {}
        }

        // Spill path: acquire `spill` before `inner` to serialize spill write order while keeping
        // `inner` unlocked during disk open/write I/O.
        {
            let mut spill = self.lock_spill();
            let first_spill_head = {
                let mut inner = self.lock();
                // Discard may have won the race while we waited for the spill lock.
                if inner.finished || inner.spill_retired {
                    return;
                }
                self.record_chunk_arrival(&mut inner, chunk);
                let inner = &mut *inner;
                let head_for_spill = if !inner.head_truncated {
                    inner.head_truncated = true;
                    if !inner.memory.is_empty() {
                        inner.tail_ring.push(&inner.memory);
                    }
                    let captured = (self.shared.spill_cap > 0).then(|| inner.memory.clone());
                    if captured.is_some() {
                        inner.spill_opening = true;
                    }
                    let room = self.shared.memory_cap.saturating_sub(inner.memory.len());
                    if room > 0 {
                        let take = room.min(chunk.len());
                        inner.memory.extend_from_slice(&chunk[..take]);
                    }
                    captured
                } else {
                    None
                };
                inner.tail_ring.push(chunk);
                inner.total_bytes = inner.total_bytes.saturating_add(chunk.len() as u64);
                self.shared
                    .total_bytes
                    .store(inner.total_bytes, Ordering::Release);
                head_for_spill
            };

            let mut opened_path: Option<PathBuf> = None;
            if let Some(head_bytes) = first_spill_head {
                let dir = self.shared.spill_dir.clone().unwrap_or_else(spill_root_dir);
                let mut sink = SpillSink::new_in_dir(dir, self.shared.spill_cap);
                if sink.open() {
                    if !head_bytes.is_empty() {
                        sink.write(&head_bytes);
                    }
                    sink.write(chunk);
                    opened_path = sink.path().map(PathBuf::from);
                }
                *spill = Some(sink);
            } else if let Some(sink) = spill.as_mut() {
                sink.write(chunk);
            }

            if let Some(sink) = spill.as_ref() {
                let mut inner = self.lock();
                if opened_path.is_some() {
                    inner.spill_path = opened_path;
                }
                inner.apply_spill_meta(sink);
            }
        }
        if let Some(ref tap) = self.shared.raw_tap {
            tap.on_chunk(chunk);
        }
        self.shared.notify.notify_waiters();
    }

    /// Flush any buffered disk spill writes so readers immediately observe all written bytes.
    pub fn flush_spill(&self) {
        if let Some(sink) = self.lock_spill().as_mut() {
            sink.flush();
            self.lock().apply_spill_meta(sink);
        }
    }

    /// Mark the stream as finished (EOF), flush and close the spill writer, and wake all waiters.
    pub fn finish(&self) {
        self.seal(true);
    }

    /// Seal an interrupted stream without marking it complete. Later cleanup
    /// must preserve the first terminal reason for this channel.
    pub(crate) fn finish_interrupted(&self) {
        self.seal(false);
    }

    /// The blocking pool and the fallback thread both rejected the last I/O task. Wake readers
    /// without taking `spill` on the reactor. A reader or process settlement flushes the writer.
    pub(crate) fn interrupt_without_flush(&self) {
        // `reached_eof` starts false. Preserve an earlier terminal reason if cleanup won the race.
        self.lock().finished = true;
        self.shared.notify.notify_waiters();
    }

    pub(crate) fn reached_eof(&self) -> bool {
        self.lock().reached_eof
    }

    fn seal(&self, eof: bool) {
        {
            let mut spill = self.lock_spill();
            if let Some(sink) = spill.as_mut() {
                sink.finish();
            }
            let mut inner = self.lock();
            if let Some(sink) = spill.as_ref() {
                inner.apply_spill_meta(sink);
            }
            if !inner.finished {
                inner.finished = true;
                inner.reached_eof = eof;
            }
        }
        self.shared.notify.notify_waiters();
    }

    pub fn total_bytes(&self) -> u64 {
        self.shared.total_bytes.load(Ordering::Acquire)
    }

    pub fn head_bytes(&self) -> usize {
        self.lock().memory.len()
    }

    pub fn readable_bytes(&self) -> u64 {
        self.lock().readable_bytes()
    }

    pub fn is_finished(&self) -> bool {
        self.lock().finished
    }

    /// Atomically snapshot `(finished, total_bytes)` under `inner` so readers
    /// sampling after `RawReader::new` cannot pair a stale byte count with a later `finish()`.
    pub(crate) fn finish_and_total_bytes(&self) -> (bool, u64) {
        let inner = self.lock();
        (inner.finished, inner.total_bytes)
    }

    pub fn is_head_truncated(&self) -> bool {
        self.lock().head_truncated
    }

    #[cfg(test)]
    pub(crate) fn saturate_without_spill_for_test(&self, data: &[u8]) {
        let mut spill = self.lock_spill();
        *spill = None;
        let mut inner = self.lock();
        inner.memory.clear();
        inner.memory.extend_from_slice(data);
        inner.tail_ring.push(data);
        inner.total_bytes = data.len() as u64;
        inner.head_truncated = true;
        inner.spill_opening = false;
        self.shared
            .total_bytes
            .store(inner.total_bytes, Ordering::Release);
        drop(inner);
        drop(spill);
        self.shared.notify.notify_waiters();
    }

    pub fn log_truncated(&self) -> bool {
        let inner = self.lock();
        inner.capture_truncated() || inner.spill_read_error.is_some()
    }

    pub fn spill_path(&self) -> Option<PathBuf> {
        self.lock().spill_path.clone()
    }

    pub fn spill_bytes(&self) -> u64 {
        self.lock().spill_bytes_written
    }

    pub fn spill_error(&self) -> Option<String> {
        self.lock().spill_error()
    }

    pub fn last_output_at(&self) -> Option<Instant> {
        self.lock().last_output_at
    }

    pub fn last_sequence(&self) -> u64 {
        self.lock().last_sequence
    }

    pub fn encoding(&self) -> StreamEncoding {
        self.read_encoding(None)
    }

    pub(super) fn read_encoding(&self, encoding: Option<StreamEncoding>) -> StreamEncoding {
        let requested = encoding.unwrap_or(self.shared.encoding);
        if requested == StreamEncoding::Auto {
            self.lock().resolve_encoding(requested)
        } else {
            requested
        }
    }

    pub fn strip_ansi(&self) -> bool {
        self.shared.strip_ansi
    }

    pub fn first_ansi_offset(&self) -> Option<u64> {
        self.lock().first_ansi_offset
    }

    /// A negative result lets plain, newline-free logs skip all line lookahead.
    pub(super) fn may_have_cursor_edits(&self, encoding: StreamEncoding) -> bool {
        let inner = self.lock();
        inner.has_cr_or_backspace
            || inner.first_ansi_offset.is_some()
            || encoding != inner.resolve_encoding(self.shared.encoding)
    }

    /// Forward bytes to this channel only while the caller is collecting its bounded capture.
    /// Retained log records must not extend the lifetime of a verification preview.
    pub(crate) fn capture_tap(&self, existing: Option<RawByteTap>) -> RawByteTap {
        let capture = Arc::downgrade(&self.shared);
        RawByteTap::new(move |chunk| {
            if let Some(shared) = capture.upgrade() {
                OutputChannel { shared }.push(chunk);
            }
            if let Some(tap) = &existing {
                tap.on_chunk(chunk);
            }
        })
    }

    /// Async notification future that wakes whenever new bytes are pushed or `finish()` is called.
    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.shared.notify.notified()
    }

    pub(crate) fn lease_spill(&self) -> Option<SpillReadLease> {
        let mut inner = self.lock();
        if inner.spill_retired {
            return None;
        }
        inner.active_readers += 1;
        Some(SpillReadLease(self.clone()))
    }

    /// Retire immediately on discard or eviction. The final reader unlinks outside `inner`.
    pub fn remove_spill_file(&self) {
        let mut inner = self.lock();
        if inner.spill_retired {
            return;
        }
        inner.spill_retired = true;
        if inner.active_readers == 0 {
            drop(inner);
            self.unlink_spill();
        }
    }

    fn unlink_spill(&self) {
        let sink = self.lock_spill().take();
        if let Some(mut sink) = sink {
            sink.remove_file();
        }
    }

    /// Return a copy of the retained in-memory head bytes (up to `memory_cap`, default 512 KiB).
    pub fn memory_head(&self) -> Vec<u8> {
        self.lock().memory.clone()
    }

    /// Return a slice of the retained in-memory head without touching disk.
    pub fn memory_head_range(&self, start: usize, max_len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        self.read_memory_head_into(start, max_len, &mut out);
        out
    }

    /// Copy a slice of the retained in-memory head into a reusable buffer without touching disk.
    pub fn read_memory_head_into(&self, start: usize, max_len: usize, out: &mut Vec<u8>) {
        out.clear();
        let inner = self.lock();
        if start >= inner.memory.len() || max_len == 0 {
            return;
        }
        let end = start.saturating_add(max_len).min(inner.memory.len());
        out.extend_from_slice(&inner.memory[start..end]);
    }

    /// Copy up to `dst.len()` bytes of the retained in-memory head directly into `dst` (zero alloc).
    pub fn read_memory_head_slice(&self, start: usize, dst: &mut [u8]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        let inner = self.lock();
        if start >= inner.memory.len() {
            return 0;
        }
        let n = (inner.memory.len() - start).min(dst.len());
        dst[..n].copy_from_slice(&inner.memory[start..start + n]);
        n
    }

    /// Open a verified single-handle [`SpillReader`] for multi-chunk scans when a spill file exists.
    /// Returns `Ok(None)` when all output is still strictly in memory, `Ok(Some((reader, readable)))`
    /// on healthy spill, or `Err(message)` while recording `spill_read_error` on spill failure.
    pub fn open_spill_reader(&self) -> Result<Option<(SpillReader, u64)>, String> {
        if self.shared.spill_cap == 0 || !self.lock().head_truncated {
            return Ok(None);
        }
        let mut spill = self.lock_spill();
        let Some(sink) = spill.as_mut() else {
            return Ok(None);
        };
        let result = sink.open_reader();
        let mem_len = self.publish_spill_read(sink, result.as_ref().err());
        let reader = result?;
        let readable = mem_len.max(reader.len());
        Ok(Some((reader, readable)))
    }

    fn publish_spill_read(&self, sink: &SpillSink, error: Option<&String>) -> u64 {
        #[cfg(test)]
        tests::before_spill_publish();
        let mut inner = self.lock();
        inner.apply_spill_meta(sink);
        inner.spill_read_error = error.cloned();
        inner.memory.len() as u64
    }

    pub(crate) fn record_spill_read_error(&self, err: String) {
        self.lock().spill_read_error = Some(err);
    }

    /// Verify spill file health and return the current readable byte watermark.
    /// If the spill file vanished or was replaced, records `spill_read_error` and returns `Err`.
    pub fn probe_readable_bytes(&self) -> Result<u64, String> {
        {
            let inner = self.lock();
            if self.shared.spill_cap == 0 || !inner.head_truncated {
                return Ok(inner.memory.len() as u64);
            }
        }
        let mut spill = self.lock_spill();
        let Some(sink) = spill.as_mut() else {
            return Ok(self.lock().memory.len() as u64);
        };
        if let Some(err) = sink.error() {
            self.lock().apply_spill_meta(sink);
            return Err(err.to_owned());
        }
        sink.flush();
        let result = sink.stat_len();
        let mem_len = self.publish_spill_read(sink, result.as_ref().err());
        Ok(mem_len.max(result?))
    }

    /// Return `(start_offset, bytes)` for up to `max_bytes` from the true tail of the stream.
    pub fn tail_raw_with_offset(&self, max_bytes: usize) -> (u64, Vec<u8>) {
        let inner = self.lock();
        let bytes = if inner.head_truncated {
            inner.tail_ring.tail(max_bytes)
        } else {
            let count = max_bytes.min(inner.memory.len());
            inner.memory[inner.memory.len() - count..].to_vec()
        };
        let start = inner.total_bytes.saturating_sub(bytes.len() as u64);
        (start, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::sync::mpsc;
    use std::time::Duration;
    use uuid::Uuid;

    thread_local! {
        static BEFORE_PUBLISH: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    }

    pub(super) fn before_spill_publish() {
        if let Some(pause) = BEFORE_PUBLISH.take() {
            pause();
        }
    }

    #[test]
    fn spill_reader_and_probe_publish_before_a_competing_writer_advances_the_watermark() {
        let dir = std::env::temp_dir().join(format!("agyrs-ch-race-{}", Uuid::new_v4()));
        for open_reader in [true, false] {
            let channel = OutputChannel::with_config(ChannelConfig {
                memory_cap: 2,
                spill_cap: 8,
                spill_dir: Some(dir.clone()),
                ..ChannelConfig::default()
            });
            channel.push(b"abcd");
            let (ready_tx, ready_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let reader = channel.clone();
            let reading = std::thread::spawn(move || {
                BEFORE_PUBLISH.set(Some(Box::new(move || {
                    ready_tx.send(()).unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                })));
                if open_reader {
                    reader.open_spill_reader().unwrap().unwrap().1
                } else {
                    reader.probe_readable_bytes().unwrap()
                }
            });
            ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let writer = channel.clone();
            let writing = std::thread::spawn(move || {
                // The reader has completed disk I/O and has yet to acquire `inner`.
                assert!(writer.shared.spill.try_lock().is_none());
                assert_eq!(writer.readable_bytes(), 4);
                resume_tx.send(()).unwrap();
                writer.push(b"efghi");
            });
            assert_eq!(reading.join().unwrap(), 4);
            writing.join().unwrap();
            assert_eq!(channel.spill_bytes(), 8);
            assert_eq!(channel.readable_bytes(), 8);
            assert!(channel.log_truncated());
            channel.finish();
            assert_eq!(
                fs::read(channel.spill_path().unwrap()).unwrap(),
                b"abcdefgh"
            );
            channel.remove_spill_file();
        }
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn line_reader_uses_verified_spill_length_when_the_first_write_is_publishing() {
        use crate::output::{LineSelectParams, select_log_lines};
        let dir = std::env::temp_dir().join(format!("agyrs-ch-publish-{}", Uuid::new_v4()));
        for cap in [8, 32] {
            let channel = OutputChannel::with_config(ChannelConfig {
                memory_cap: 4,
                spill_cap: cap,
                spill_dir: Some(dir.clone()),
                ..Default::default()
            });
            channel.push(b"one\ntwo\nend\n");
            // Recreate the narrow interval after the sink writes and before publication.
            // Opening the reader publishes the real sink metadata under the spill lock.
            {
                let mut inner = channel.lock();
                inner.spill_path = None;
                inner.spill_opening = true;
                inner.spill_bytes_written = 0;
                inner.spill_truncated = false;
            }
            assert!(!channel.log_truncated());
            assert_eq!(channel.read_stats(false), (12, 4, None, false));
            let page = select_log_lines(&channel, &LineSelectParams::default());
            channel.finish();
            channel.remove_spill_file();
            fs::remove_dir(&dir).unwrap();
            assert_eq!(page.readable_bytes, cap.min(12));
            assert_eq!(page.log_truncated, cap < 12);
            assert_eq!(page.selection_truncated, cap < 12);
        }
    }

    #[test]
    fn empty_push_does_not_update_last_output_or_sequence() {
        let ch = OutputChannel::new(StreamEncoding::Auto, true);
        assert!(ch.last_output_at().is_none());
        assert_eq!(ch.last_sequence(), 0);

        ch.push(b"");
        assert!(ch.last_output_at().is_none());
        assert_eq!(ch.last_sequence(), 0);

        ch.push(b"hi");
        let first_at = ch.last_output_at().unwrap();
        let first_seq = ch.last_sequence();
        assert!(first_seq > 0);

        ch.push(b"");
        assert_eq!(ch.last_output_at(), Some(first_at));
        assert_eq!(ch.last_sequence(), first_seq);
    }

    #[test]
    fn retired_channel_ignores_late_output_before_first_spill() {
        let dir = std::env::temp_dir().join(format!("agyrs-ch-retired-{}", Uuid::new_v4()));
        let ch = OutputChannel::with_config(ChannelConfig {
            encoding: StreamEncoding::Auto,
            strip_ansi: true,
            memory_cap: 4,
            tail_capacity: 4,
            spill_cap: 1024,
            spill_dir: Some(dir.clone()),
            raw_tap: None,
        });
        ch.push(b"ok");
        let last_seq = ch.last_sequence();
        let late_writer = ch.clone();
        ch.remove_spill_file();
        assert!(late_writer.try_push_in_memory(b"x"));
        late_writer.push(b"would open a new spill");
        assert_eq!(ch.total_bytes(), 2);
        assert_eq!(ch.last_sequence(), last_seq);
        assert_eq!(ch.memory_head(), b"ok");
        assert!(ch.spill_path().is_none());
        assert!(!dir.exists());
    }

    #[test]
    fn spills_beyond_memory_cap_and_handles_vanished_spill_error() {
        let dir = std::env::temp_dir().join(format!("agyrs-ch-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let ch = OutputChannel::with_config(ChannelConfig {
            encoding: StreamEncoding::Auto,
            strip_ansi: true,
            memory_cap: 16,
            tail_capacity: 12,
            spill_cap: 1024,
            spill_dir: Some(dir.clone()),
            raw_tap: None,
        });

        ch.push(b"0123456789abcdef");
        assert!(!ch.is_head_truncated());
        assert!(ch.spill_path().is_none());

        ch.push(b"GHIJKLMNOP");
        assert!(ch.is_head_truncated());
        assert_eq!(ch.total_bytes(), 26);
        assert_eq!(ch.head_bytes(), 16);
        assert_eq!(ch.tail_raw_with_offset(8), (18, b"IJKLMNOP".to_vec()));

        let spill_path = ch.spill_path().expect("spill should have opened");
        let mut reader = crate::output::line_scan::RawReader::new(&ch);
        assert!(reader.has_spill());
        let mut buf = Vec::new();
        reader.read_into(16, 10, &mut buf);
        assert_eq!(buf, b"GHIJKLMNOP");
        drop(reader);

        // Close writer, remove spill file externally, and verify RawReader reports an error.
        ch.finish();
        ch.record_spill_read_error("transient error".into());
        assert_eq!(ch.read_stats(true), (26, 26, None, false));
        fs::remove_file(&spill_path).unwrap();
        assert_eq!(ch.read_stats(false), (26, 26, None, false));
        let (total, readable, error, truncated) = ch.read_stats(true);
        assert_eq!((total, readable, truncated), (26, 16, true));
        assert!(error.is_some_and(|e| e.contains("spill log disappeared")));
        let page = crate::output::select_log_lines(&ch, &Default::default());
        assert!(page.log_truncated && page.selection_truncated);
        assert!(page.spill_error.is_some());
        let failed_reader = crate::output::line_scan::RawReader::new(&ch);
        assert!(
            failed_reader
                .error()
                .is_some_and(|err| err.contains("spill log disappeared"))
        );
        assert!(ch.log_truncated());
        assert!(ch.spill_error().is_some());
        // Memory head and true tail ring remain intact.
        assert_eq!(ch.memory_head(), b"0123456789abcdef");
        assert_eq!(ch.tail_raw_with_offset(10), (16, b"GHIJKLMNOP".to_vec()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw_tap_streams_all_bytes_beyond_memory_and_spill_caps() {
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink = Arc::clone(&captured);
        let ch = OutputChannel::with_config(ChannelConfig {
            encoding: StreamEncoding::Auto,
            strip_ansi: true,
            memory_cap: 8,
            tail_capacity: 8,
            spill_cap: 0,
            spill_dir: None,
            raw_tap: Some(RawByteTap::new(move |chunk| {
                sink.lock().extend_from_slice(chunk);
            })),
        });

        ch.push(b"01234567");
        ch.push(b"89abcdef");
        ch.push(b"XYZ");
        ch.finish();
        ch.push(b"ignored-after-finish");

        assert_eq!(ch.total_bytes(), 19);
        assert_eq!(*captured.lock(), b"0123456789abcdefXYZ");
    }

    #[test]
    fn try_push_in_memory_accepts_within_cap_and_defers_spill_or_tap() {
        let dir = std::env::temp_dir().join(format!("agyrs-ch-mem-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let ch = OutputChannel::with_config(ChannelConfig {
            encoding: StreamEncoding::Auto,
            strip_ansi: true,
            memory_cap: 16,
            tail_capacity: 12,
            spill_cap: 1024,
            spill_dir: Some(dir.clone()),
            raw_tap: None,
        });

        assert!(ch.try_push_in_memory(b""));
        assert!(ch.last_output_at().is_none());
        assert_eq!(ch.last_sequence(), 0);

        assert!(ch.try_push_in_memory(b"01234567"));
        assert!(ch.try_push_in_memory(b"89abcdef"));
        assert_eq!(ch.total_bytes(), 16);
        assert!(!ch.is_head_truncated());
        assert!(ch.spill_path().is_none());
        assert_eq!(ch.memory_head(), b"0123456789abcdef");

        // Overflowing `memory_cap` must defer without touching disk spill.
        assert!(!ch.try_push_in_memory(b"GHIJ"));
        assert_eq!(ch.total_bytes(), 16);
        assert!(!ch.is_head_truncated());
        assert!(ch.spill_path().is_none());

        // Worker-offloaded `push` performs the spill cleanly.
        ch.push(b"GHIJ");
        assert!(ch.is_head_truncated());
        assert!(ch.spill_path().is_some());
        assert_eq!(ch.total_bytes(), 20);

        // Once spilled (`head_truncated`), even a 1-byte chunk defers to `push`.
        assert!(!ch.try_push_in_memory(b"K"));
        ch.push(b"K");
        assert_eq!(ch.total_bytes(), 21);

        ch.finish();
        assert!(ch.try_push_in_memory(b"after-finish"));
        assert_eq!(ch.total_bytes(), 21);

        // Configured `raw_tap` must always defer off the IOCP reactor thread.
        let tapped = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink = Arc::clone(&tapped);
        let ch_tap = OutputChannel::with_config(ChannelConfig {
            encoding: StreamEncoding::Auto,
            strip_ansi: true,
            memory_cap: 64,
            tail_capacity: 64,
            spill_cap: 0,
            spill_dir: None,
            raw_tap: Some(RawByteTap::new(move |bytes| {
                sink.lock().extend_from_slice(bytes);
            })),
        });
        assert!(!ch_tap.try_push_in_memory(b"abc"));
        assert_eq!(ch_tap.total_bytes(), 0);
        assert!(tapped.lock().is_empty());
        ch_tap.push(b"abc");
        assert_eq!(ch_tap.total_bytes(), 3);
        assert_eq!(*tapped.lock(), b"abc");

        let _ = fs::remove_dir_all(&dir);
    }
}

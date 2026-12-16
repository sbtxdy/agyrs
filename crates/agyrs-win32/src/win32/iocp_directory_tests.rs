use super::super::{
    IocpReactor, dequeue,
    tests::{REACTOR_TEST_SERIAL, wait_for_reactor_idle},
};
use super::*;
use std::fs;
use std::time::Instant;
use windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED;

const WAIT: Duration = Duration::from_secs(3);
type Record = FILE_NOTIFY_EXTENDED_INFORMATION;

fn put(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn record(name: &str, action: u32, directory: bool, more: bool) -> Vec<u8> {
    let mut bytes = vec![0; offset_of!(Record, FileName)];
    let encoded: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    put(&mut bytes, offset_of!(Record, Action), action);
    put(
        &mut bytes,
        offset_of!(Record, FileNameLength),
        encoded.len() as u32,
    );
    if directory {
        put(
            &mut bytes,
            offset_of!(Record, FileAttributes),
            FILE_ATTRIBUTE_DIRECTORY,
        );
    }
    bytes.extend(encoded);
    if more {
        let next = bytes.len().next_multiple_of(4);
        bytes.resize(next, 0);
        put(&mut bytes, offset_of!(Record, NextEntryOffset), next as u32);
    }
    bytes
}

#[test]
fn extended_records_preserve_paths_actions_and_unpadded_tail() {
    let mut packet = record(r"src\旧📁", FILE_ACTION_RENAMED_OLD_NAME, true, true);
    packet.extend(record(r"src\新", FILE_ACTION_RENAMED_NEW_NAME, true, true));
    packet.extend(record("x", FILE_ACTION_MODIFIED, false, false));
    let changes = decode(&packet).expect("valid extended packet");
    assert_eq!(changes.len(), 3);
    assert_eq!(changes[0].relative_path, Path::new(r"src\旧📁"));
    assert_eq!(changes[0].action, DirectoryAction::RenamedFrom);
    assert_eq!(changes[1].relative_path, Path::new(r"src\新"));
    assert_eq!(changes[1].action, DirectoryAction::RenamedTo);
    assert!(changes[0].is_directory && changes[1].is_directory);
    assert_eq!(changes[2].action, DirectoryAction::Modified);
    assert!(!changes[2].is_directory);
    for len in 0..packet.len() {
        assert_eq!(decode(&packet[..len]), None, "truncated at {len}");
    }
}

#[test]
fn malformed_records_reject_the_whole_batch() {
    for name in ["", "a\0b", r"..\x", r"C:\x", r"\x"] {
        assert!(decode(&record(name, FILE_ACTION_ADDED, false, false)).is_none());
    }
    for (field, value) in [
        (offset_of!(Record, NextEntryOffset), 4),
        (offset_of!(Record, NextEntryOffset), 87),
        (offset_of!(Record, NextEntryOffset), u32::MAX - 3),
        (offset_of!(Record, Action), 99),
        (offset_of!(Record, FileNameLength), 1),
        (offset_of!(Record, FileNameLength), u32::MAX - 1),
    ] {
        let mut bytes = record("z", FILE_ACTION_REMOVED, false, false);
        put(&mut bytes, field, value);
        assert!(decode(&bytes).is_none());
    }
}

#[test]
fn unsupported_volume_or_missing_export_declines_native_watch() {
    for (fs, reader) in [
        ("ReFS", resolve_reader()),
        ("FAT32", resolve_reader()),
        ("NTFS", None),
    ] {
        let error = ntfs_reader(fs, reader).expect_err("unsupported");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }
}

struct TestDir(PathBuf);

impl TestDir {
    fn ntfs() -> Option<Self> {
        let path = std::env::temp_dir().join(format!("agyrs-iocp-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).expect("watch fixture");
        let dir = Self(path);
        match open_directory(&dir.0) {
            Ok(_) => Some(dir),
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                eprintln!("NTFS watch unavailable: {err}");
                None
            }
            Err(err) => panic!("open NTFS fixture: {err}"),
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn ntfs_shared_worker_observes_subtree_and_drains_drop_and_unexpected_cancel() {
    let _serial = REACTOR_TEST_SERIAL.lock();
    let Some(dir) = TestDir::ntfs() else { return };
    let subdir = dir.0.join("src");
    fs::create_dir(&subdir).expect("nested directory");
    let (tx, rx) = mpsc::channel();
    let watch = register_directory_watch(&dir.0, move |event| {
        let _ = tx.send(event);
    })
    .expect("arm");
    let before = subdir.join("甲.rs");
    let after = subdir.join("乙.rs");
    fs::write(&before, "first").expect("add");
    fs::write(&before, "second").expect("modify");
    fs::rename(&before, &after).expect("rename");
    fs::remove_file(&after).expect("remove");
    fs::create_dir(subdir.join("child")).expect("create child");
    use DirectoryAction::*;
    let mut expected = vec![
        (Added, r"src\甲.rs", false),
        (Modified, r"src\甲.rs", false),
        (RenamedFrom, r"src\甲.rs", false),
        (RenamedTo, r"src\乙.rs", false),
        (Removed, r"src\乙.rs", false),
        (Added, r"src\child", true),
    ];
    let deadline = Instant::now() + WAIT;
    while !expected.is_empty() {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|err| panic!("{err}, missing {expected:?}"));
        let DirectoryEvent::Changes(batch) = event else {
            panic!("{event:?}")
        };
        for change in batch {
            expected.retain(|&(action, path, directory)| {
                change.action != action
                    || change.relative_path != Path::new(path)
                    || change.is_directory != directory
            });
        }
    }
    drop(watch);
    assert!(!wait_for_reactor_idle(WAIT).worker_running);
    assert!(
        rx.try_iter()
            .all(|event| matches!(event, DirectoryEvent::Changes(_)))
    );

    // Cancel a live request without closing the registration, as on external cancellation.
    let (tx, rx) = mpsc::channel();
    let watch = register_directory_watch(&dir.0, move |event| {
        let _ = tx.send(event);
    })
    .expect("rearm");
    get_reactor()
        .expect("reactor")
        .enqueue(ReactorCmd::CancelDirectory(watch.key), false)
        .expect("cancel");
    assert_eq!(rx.recv_timeout(WAIT), Ok(DirectoryEvent::Interrupted));
    assert!(!wait_for_reactor_idle(WAIT).worker_running);
    drop(watch);
}

#[test]
fn ntfs_root_deletion_is_terminal() {
    let _serial = REACTOR_TEST_SERIAL.lock();
    let Some(dir) = TestDir::ntfs() else { return };
    let (tx, rx) = mpsc::channel();
    let _watch = register_directory_watch(&dir.0, move |event| {
        let _ = tx.send(event);
    })
    .expect("arm");
    fs::remove_dir(&dir.0).expect("delete watched root");
    assert_eq!(rx.recv_timeout(WAIT), Ok(DirectoryEvent::RootRemoved));
    assert!(!wait_for_reactor_idle(WAIT).worker_running);
}

fn test_slot(
    reactor: &IocpReactor,
    dir: &TestDir,
) -> (usize, DirectorySlot, mpsc::Receiver<DirectoryEvent>) {
    let key = alloc_key(TAG_DIRECTORY).expect("directory key");
    let (tx, rx) = mpsc::channel();
    let (handle, reader) = open_directory(&dir.0).expect("NTFS");
    let slot = DirectorySlot {
        handle: bind_overlapped(reactor, handle, key).expect("bind"),
        reader,
        read: PinnedOverlappedRead::new(),
        callback: Box::new(move |event| {
            let _ = tx.send(event);
        }),
        closed: Arc::default(),
    };
    (key, slot, rx)
}

#[test]
fn ntfs_root_deletion_while_child_completion_is_queued_is_terminal() {
    let Some(dir) = TestDir::ntfs() else { return };
    let child = dir.0.join("child.rs");
    fs::write(&child, "first").expect("seed");
    let reactor = IocpReactor::new().expect("isolated port");
    let (key, slot, rx) = test_slot(&reactor, &dir);
    assert_eq!(
        slot.event(Some(ERROR_ACCESS_DENIED), 0),
        DirectoryEvent::Interrupted
    );
    let (ready, armed) = mpsc::channel();
    let mut slots = HashMap::new();
    arm(&mut slots, key, slot, ready);
    armed.recv_timeout(WAIT).expect("ack").expect("arm");

    // Delay dispatch so the first read completes for the child, then the root
    // is deleted before the worker can arm its next read.
    fs::remove_file(child).expect("delete child");
    let packet = dequeue(&reactor, 3000).expect("child packet");
    assert_eq!(packet.error, None);
    assert!(packet.bytes > 0);
    fs::remove_dir(&dir.0).expect("delete watched root");
    complete(&mut slots, key, packet.ov_ptr, packet.error, packet.bytes);
    if slots.contains_key(&key) {
        // Some systems report deletion asynchronously on the second read.
        assert!(matches!(
            rx.recv_timeout(WAIT),
            Ok(DirectoryEvent::Changes(_))
        ));
        let packet = dequeue(&reactor, 3000).expect("root packet");
        complete(&mut slots, key, packet.ov_ptr, packet.error, packet.bytes);
    }
    assert_eq!(rx.recv_timeout(WAIT), Ok(DirectoryEvent::RootRemoved));
    assert!(slots.is_empty());
}

#[test]
fn ntfs_failed_worker_drains_directory_and_pipe_without_mixing_counts() {
    use super::super::{tests::test_pipe, worker};
    let Some(dir) = TestDir::ntfs() else { return };
    let reactor = IocpReactor::new().expect("isolated port");
    let (key, slot, events) = test_slot(&reactor, &dir);
    let (ready, armed) = mpsc::channel();
    let (pipe, _writer, pipe_rx) = test_pipe(&reactor, false);
    {
        let mut shared = reactor.shared.lock();
        shared.worker_running = true;
        shared
            .pending_cmds
            .extend([ReactorCmd::RegisterDirectory { key, slot, ready }, pipe]);
    }
    // Fail both dispatch and the first drain. A replacement must inherit both reads.
    worker::run(&reactor, |_| None);
    armed.try_recv().expect("ack").expect("armed");
    assert_eq!(events.try_recv(), Ok(DirectoryEvent::Interrupted));
    assert_eq!(pipe_rx.try_recv(), Ok("interrupted"));
    {
        let mut shared = reactor.shared.lock();
        assert_eq!(shared.active_pipes, 1);
        assert_eq!(shared.undrained.len(), 2);
        assert!(shared.undrained.contains_key(&key));
        shared.worker_running = true;
    }
    worker::run(&reactor, |_| dequeue(&reactor, 3000));
    let shared = reactor.shared.lock();
    assert!(shared.undrained.is_empty());
    assert!(!shared.worker_running);
    assert_eq!(shared.active_pipes, 0);
}

#[test]
fn ntfs_overflow_rearms_and_keeps_the_pinned_read_until_cancel_completion() {
    let Some(dir) = TestDir::ntfs() else { return };
    let reactor = IocpReactor::new().expect("isolated port");
    let (key, slot, rx) = test_slot(&reactor, &dir);
    assert_eq!(slot.event(None, 0), DirectoryEvent::Rescan);
    assert_eq!(
        slot.event(Some(ERROR_NOTIFY_ENUM_DIR), 0),
        DirectoryEvent::Rescan
    );
    assert_eq!(
        slot.event(Some(ERROR_OPERATION_ABORTED), 0),
        DirectoryEvent::Interrupted
    );
    assert_eq!(
        slot.event(None, PIPE_BUFFER_BYTES + 1),
        DirectoryEvent::Interrupted
    );
    let (ready, armed) = mpsc::channel();
    let mut slots = HashMap::new();
    arm(&mut slots, key, slot, ready);
    armed.recv_timeout(WAIT).expect("ack").expect("arm");
    // Leave the first completion queued while the per-handle kernel buffer fills.
    let long = "x".repeat(128);
    for i in 0..256 {
        fs::write(dir.0.join(format!("{long}{i}")), "").expect("burst");
    }
    let dispatch = |slots: &mut HashMap<_, _>| {
        let packet = dequeue(&reactor, 3000).expect("IOCP packet");
        assert_eq!(packet.key, key);
        complete(slots, key, packet.ov_ptr, packet.error, packet.bytes);
        rx.recv_timeout(WAIT).expect("event")
    };
    let first = dispatch(&mut slots);
    if first != DirectoryEvent::Rescan {
        assert_eq!(dispatch(&mut slots), DirectoryEvent::Rescan);
    }
    assert!(slots[&key].read.in_flight());
    fs::write(dir.0.join("after.rs"), "").expect("post-overflow");
    assert!(
        matches!(dispatch(&mut slots), DirectoryEvent::Changes(changes)
        if changes.iter().any(|change| change.relative_path == Path::new("after.rs")))
    );
    slots[&key].cancel_io();
    assert!(slots[&key].read.in_flight());
    assert_eq!(dispatch(&mut slots), DirectoryEvent::Interrupted);
    assert!(slots.is_empty());
}

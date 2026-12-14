use super::*;
use crate::commit::fs_ops::{create_dir_alias, remove_dir_alias};
use crate::tests::{TestDir, isolated_plugin_data};
use crate::{
    EditServices, FileIdentity, PlatformFsBackend, register_platform_fs_backend, run_apply_edits,
    run_apply_edits_with_services, run_checkpoint,
};
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::io;
use std::pin::Pin;
use std::sync::mpsc;
use std::task::{Context, Poll, Waker};
use tokio::sync::oneshot;
use tokio::time::timeout;

const WATCHDOG: Duration = Duration::from_secs(10);

fn resident() -> ToolRuntimeConfig {
    ToolRuntimeConfig::default().with_workspace_engine(Some(WorkspaceEngine::global()))
}

fn edit(path: &str, replacement: &str) -> Value {
    json!({"path": path, "target": "seed", "replacement": replacement})
}

async fn apply(root: &Path, edits: impl Into<Vec<Value>>) -> ToolOutput {
    run_apply_edits(json!({"edits": edits.into()}), root, resident()).await
}

fn assert_tx(out: ToolOutput, id: u64) {
    assert!(
        !out.is_error && out.text.contains(&format!("[tx: t{id:03}]")),
        "{}",
        out.text
    );
}

fn assert_conflict(out: ToolOutput) {
    assert!(
        out.is_error && out.text.contains("changed on disk"),
        "{}",
        out.text
    );
}

fn assert_pending(future: Pin<&mut impl Future>) {
    assert!(
        future
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
}

async fn wait_for_exclusive_waiter() {
    // The test already holds a shared guard. Tokio queues later readers behind a writer.
    timeout(WATCHDOG, async {
        while COMMIT_GATE.try_read().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("exclusive operation did not queue behind the commit");
}

struct PausedSwap {
    pause_on: &'static str,
    entered: Mutex<Option<oneshot::Sender<()>>>,
    resume: Mutex<mpsc::Receiver<()>>,
}

impl PlatformFsBackend for PausedSwap {
    fn atomic_replace(&self, src: &Path, dst: &Path) -> io::Result<()> {
        let staged = fs::read_to_string(src)?;
        if staged == "inject-failure" {
            return Err(io::Error::other("injected swap failure"));
        }
        if staged == self.pause_on
            && let Some(entered) = self.entered.lock().take()
        {
            entered.send(()).expect("signal atomic swap");
            self.resume
                .lock()
                .recv_timeout(WATCHDOG)
                .expect("resume swap");
        }
        fs::rename(src, dst)
    }

    fn file_identity(&self, _: &Path, _: bool) -> io::Result<FileIdentity> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn pause_swap(pause_on: &'static str) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (entered, ready) = oneshot::channel();
    let (release, resume) = mpsc::channel();
    register_platform_fs_backend(PausedSwap {
        pause_on,
        entered: Mutex::new(Some(entered)),
        resume: Mutex::new(resume),
    });
    (ready, release)
}

#[test]
fn replacement_slots_deduplicate_aliases_and_fall_back_for_uncertain_batches() {
    let path = PathBuf::from(r"C:\work\file.txt");
    let mut write = PlannedWrite::new_write(path.clone(), "file.txt".into(), false);
    write.source = DiskSnapshot::regular(b"seed".to_vec(), None);
    let mut alias = write.clone();
    alias.write_target_path = PathBuf::from(r"C:\WORK\FILE.txt.");
    assert_eq!(
        replacement_slots(&[write.clone(), alias]),
        Some(vec![slot_for_entry(&path)])
    );

    let mut preview = write.clone();
    preview.is_no_op = true;
    preview.bound_preview = true;
    assert_eq!(
        replacement_slots(&[preview]),
        Some(vec![slot_for_entry(&path)])
    );
    for uncertain in [
        r"\\host\share\file.txt",
        r"C:\work\FILE~1.TXT",
        r"C:\work\.AGY-TMP-1-2.tmp",
    ] {
        let mut other = write.clone();
        other.write_target_path = PathBuf::from(uncertain);
        assert_eq!(replacement_slots(&[write.clone(), other]), None);
    }
    let rename = PlannedWrite::new_case_rename(
        path.clone(),
        "file.txt".into(),
        path.with_file_name("File.txt"),
        "File.txt".into(),
    );
    let create = PlannedWrite::new_write(path.with_file_name("new.txt"), "new.txt".into(), true);
    for other in [
        rename,
        create,
        PlannedWrite::new_delete(path, "file.txt".into()),
    ] {
        assert_eq!(replacement_slots(&[write.clone(), other]), None);
    }
}

#[tokio::test]
async fn distinct_commit_finishes_during_hot_swap_and_checkpoint_sees_journal_order() {
    if !isolated_plugin_data::in_child() {
        return;
    }
    let dir = TestDir::new("hot-commit");
    let root = dir.path();
    fs::create_dir(root.join("src")).expect("create src");
    create_dir_alias(&root.join("src"), &root.join("alias"));
    let hot = root.join("src/a.txt");
    let other = root.join("src/b.txt");
    assert_ne!(slot_for_entry(&hot), slot_for_entry(&other));
    fs::write(&hot, "seed").expect("seed hot file");
    // A checkpoint may restore the same bytes before a queued contender gets the
    // gate. Make that replacement distinguishable even on coarse timestamp clocks.
    fs::File::options()
        .write(true)
        .open(&hot)
        .expect("open seed")
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .expect("age seed");
    fs::write(&other, "seed").expect("seed other file");

    let (ready, release) = pause_swap("winner");
    let first_root = root.to_owned();
    let first =
        tokio::spawn(async move { apply(&first_root, [edit("src/a.txt", "winner")]).await });
    timeout(WATCHDOG, ready)
        .await
        .expect("reach swap")
        .expect("first swap");

    // All competitors plan the same original bytes before the first swap is released.
    let mut waiters = Vec::new();
    for path in ["src/a.txt", "src/A.TXT", "alias/a.txt", "src/./a.txt"] {
        let mut waiter = Box::pin(apply(root, [edit(path, "loser")]));
        assert_pending(waiter.as_mut());
        waiters.push(waiter);
    }
    let distinct = timeout(WATCHDOG, apply(root, [edit("src/b.txt", "other")]))
        .await
        .expect("unrelated swap must finish while the hot file is paused");
    assert_tx(distinct, 1);
    assert_eq!(fs::read(&other).expect("distinct swap"), b"other");
    assert_eq!(fs::read(&hot).expect("before swap"), b"seed");

    // Capture the inventory at t001. Publication must wait for the in-flight swap
    // and discard the pre-swap inventory once the journal has advanced to t002.
    let mark_root = root.to_owned();
    let mark = tokio::spawn(async move {
        crate::run_checkpoint_with_evidence(
            json!({"action":"mark", "label":"during-swap"}),
            &mark_root,
            resident(),
            &[],
            None,
            Some(|_| b"pre-swap".to_vec()),
        )
        .await
    });
    wait_for_exclusive_waiter().await;
    let rollback_root = root.to_owned();
    let rollback = tokio::spawn(async move {
        run_checkpoint(
            json!({"action":"rollback", "target":"last"}),
            &rollback_root,
            resident(),
        )
        .await
    });
    release.send(()).expect("publish winner");
    timeout(WATCHDOG, async {
        assert_tx(first.await.expect("first commit"), 2);
        for waiter in waiters {
            assert_conflict(waiter.await);
        }
        let marked = mark.await.expect("join mark");
        assert!(
            !marked.is_error && marked.text.contains("Marked during-swap at t002"),
            "{}",
            marked.text
        );
        assert!(
            marked.text.contains("journal changed during capture"),
            "{}",
            marked.text
        );
        assert_tx(rollback.await.expect("join rollback"), 3);
    })
    .await
    .expect("drain hot queue and checkpoint");
    assert_eq!(fs::read(hot).expect("rolled back last"), b"seed");
    assert_eq!(fs::read(other).expect("earlier commit"), b"other");
    remove_dir_alias(&root.join("alias"));
}

#[tokio::test]
async fn reversed_batches_order_slots_and_cancel_releases_partial_acquisition() {
    if !isolated_plugin_data::in_child() {
        return;
    }
    let dir = TestDir::new("slot-order");
    let root = canonicalize_target_path(dir.path());
    let mut files = ["a.txt", "b.txt"];
    files.sort_by_key(|name| slot_for_entry(&root.join(name)));
    let [low, high] = files;
    let [low_slot, high_slot] = files.map(|name| slot_for_entry(&root.join(name)));
    assert!(low_slot < high_slot);
    for name in files {
        fs::write(root.join(name), "seed").expect("seed file");
    }
    let held = COMMIT_SLOTS[high_slot].lock().await;
    let cancel = CancellationToken::new();
    let mut cancelled = Box::pin(run_apply_edits_with_services(
        json!({"edits":[edit(high, "cancel"), edit(low, "cancel")]}),
        &root,
        resident(),
        None,
        EditServices {
            cancel: Some(&cancel),
            ..Default::default()
        },
    ));
    assert_pending(cancelled.as_mut());
    assert!(COMMIT_SLOTS[low_slot].try_lock().is_err());
    cancel.cancel();
    let out = timeout(WATCHDOG, cancelled)
        .await
        .expect("cancel waiting commit");
    assert!(out.is_error);
    assert_eq!(
        out.structured_content.expect("cancelled state")["effects"],
        "none"
    );
    assert!(COMMIT_SLOTS[low_slot].try_lock().is_ok());

    let mut first = Box::pin(apply(&root, [edit(high, "one"), edit(low, "one")]));
    let mut second = Box::pin(apply(&root, [edit(low, "two"), edit(high, "two")]));
    assert_pending(first.as_mut());
    assert_pending(second.as_mut());
    drop(held);
    let (first, second) = timeout(WATCHDOG, async { tokio::join!(first, second) })
        .await
        .expect("opposing lock order");
    assert_tx(first, 1);
    assert_conflict(second);
    for name in files {
        assert_eq!(fs::read(root.join(name)).expect("winner"), b"one");
    }
}

#[tokio::test]
async fn failed_batch_keeps_all_slots_until_reverse_rollback_finishes() {
    if !isolated_plugin_data::in_child() {
        return;
    }
    let dir = TestDir::new("batch-rollback");
    let root = canonicalize_target_path(dir.path());
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(root.join(name), "seed").expect("seed file");
    }
    let (ready, release) = pause_swap("seed");
    let batch_root = root.clone();
    let failing = tokio::spawn(async move {
        apply(
            &batch_root,
            [edit("a.txt", "partial"), edit("b.txt", "inject-failure")],
        )
        .await
    });
    timeout(WATCHDOG, ready)
        .await
        .expect("reach reverse rollback")
        .expect("rollback swap");
    assert_eq!(
        fs::read(root.join("a.txt")).expect("before restore"),
        b"partial"
    );
    for name in ["a.txt", "b.txt"] {
        assert!(
            COMMIT_SLOTS[slot_for_entry(&root.join(name))]
                .try_lock()
                .is_err()
        );
    }
    let mut overlapping = Box::pin(apply(
        &root,
        [
            json!({"path":"a.txt", "target":"partial", "replacement":"lost"}),
            edit("c.txt", "lost"),
        ],
    ));
    assert_pending(overlapping.as_mut());
    release.send(()).expect("resume rollback");
    let failed = timeout(WATCHDOG, failing)
        .await
        .expect("rollback completion")
        .expect("join failed batch");
    assert!(
        failed.is_error && failed.text.contains("injected swap failure"),
        "{}",
        failed.text
    );
    assert_eq!(
        failed.structured_content.expect("rollback state")["rollback"],
        "completed"
    );
    let stale = timeout(WATCHDOG, overlapping)
        .await
        .expect("overlapping batch");
    assert_conflict(stale);
    for name in ["a.txt", "b.txt", "c.txt"] {
        assert_eq!(fs::read(root.join(name)).expect("restored"), b"seed");
    }
}

#[tokio::test]
async fn inline_rollback_waits_for_exclusive_access_and_preserves_a_newer_commit() {
    use crate::{VerifyRequest, VerifyResult, VerifyRunner};
    use agyrs_core::process::ExecOutput;

    struct EditDuringVerify;
    impl VerifyRunner for EditDuringVerify {
        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            Box::pin(async move {
                let update = json!({"path":"a.txt", "target":"pending", "replacement":"newer"});
                assert_tx(apply(request.cwd, [update]).await, 2);
                let failure = ExecOutput {
                    exit_code: Some(1),
                    stdout: String::new(),
                    stderr: "verification failed".into(),
                    timed_out: false,
                    error: None,
                };
                VerifyResult {
                    executed: agyrs_verify::prepare_executed_verify(
                        request.command,
                        failure,
                        1,
                        request.max_bytes,
                    ),
                    job_id: None,
                    log_id: None,
                    pending_log: None,
                    capture_truncated: false,
                }
            })
        }
    }

    if !isolated_plugin_data::in_child() {
        return;
    }
    let dir = TestDir::new("verify-rollback");
    let root = dir.path();
    for name in ["a.txt", "b.txt"] {
        fs::write(root.join(name), "seed").expect("seed file");
    }
    let shared = COMMIT_GATE.read().await;
    let mut pending = Box::pin(run_apply_edits_with_services(
        json!({"edits":[edit("a.txt", "pending"), edit("b.txt", "pending")],
               "verify":"test", "rollback_on_verify_fail":true}),
        root,
        resident(),
        None,
        EditServices {
            verify_runner: Some(&EditDuringVerify),
            ..Default::default()
        },
    ));
    tokio::select! {
        out = &mut pending => panic!("rollback passed a shared guard: {}", out.text),
        () = wait_for_exclusive_waiter() => {}
    }
    assert_eq!(
        fs::read(root.join("a.txt")).expect("later commit"),
        b"newer"
    );
    drop(shared);
    let out = timeout(WATCHDOG, pending).await.expect("inline rollback");
    assert!(
        out.is_error && out.text.contains("modified after commit"),
        "{}",
        out.text
    );
    assert_eq!(
        out.structured_content.expect("rollback state")["rollback"],
        "incomplete"
    );
    assert_eq!(fs::read(root.join("a.txt")).expect("newer edit"), b"newer");
    assert_eq!(
        fs::read(root.join("b.txt")).expect("whole batch"),
        b"pending"
    );
    let restored = run_checkpoint(
        json!({"action":"rollback", "target":"initial"}),
        root,
        resident(),
    )
    .await;
    assert_tx(restored, 3);
    for name in ["a.txt", "b.txt"] {
        assert_eq!(fs::read(root.join(name)).expect("original"), b"seed");
    }
}

#[test]
fn queued_commit_cancellation_releases_slots_before_worker_is_available() {
    if !isolated_plugin_data::in_child() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let dir = TestDir::new("cancel-queued");
        let root = canonicalize_target_path(dir.path());
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        fs::write(&a, "seed").expect("seed first file");
        fs::write(&b, "seed").expect("seed queued file");
        let slot = &COMMIT_SLOTS[slot_for_entry(&b)];
        assert_ne!(slot_for_entry(&a), slot_for_entry(&b));

        let cancel = CancellationToken::new();
        let start = |path: &str, replacement: &str| {
            Box::pin(run_apply_edits_with_services(
                json!({"edits":[edit(path, replacement)]}),
                &root,
                resident(),
                None,
                EditServices {
                    cancel: Some(&cancel),
                    ..Default::default()
                },
            ))
        };
        let (ready, release) = pause_swap("winner");
        let mut first = start("a.txt", "winner");
        tokio::select! {
            out = &mut first => panic!("expected paused swap: {}", out.text),
            entered = timeout(WATCHDOG, ready) => entered.expect("reach swap").expect("first swap"),
        }
        let mut abandoned = start("b.txt", "abandoned");
        assert_pending(abandoned.as_mut());
        assert!(slot.try_lock().is_err());
        drop(abandoned);
        assert!(slot.try_lock().is_ok());

        let mut queued = start("b.txt", "cancelled");
        assert_pending(queued.as_mut());
        assert!(slot.try_lock().is_err());
        // Cancel both sides of the handoff while the only worker is still in the swap.
        cancel.cancel();
        let Poll::Ready(out) = queued
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("queued cancellation waited for a blocking worker");
        };
        assert!(out.is_error);
        assert_eq!(
            out.structured_content.expect("cancel state")["effects"],
            "none"
        );
        assert!(slot.try_lock().is_ok());
        assert_pending(first.as_mut());
        release.send(()).expect("finish first swap");
        assert_tx(
            timeout(WATCHDOG, first).await.expect("finish first commit"),
            1,
        );
        assert_eq!(fs::read(a).expect("committed file"), b"winner");
        assert_tx(apply(&root, [edit("b.txt", "retry")]).await, 2);
        assert_eq!(fs::read(b).expect("retried file"), b"retry");
    });
}

#[tokio::test]
async fn cancellation_removes_a_queued_exclusive_commit_while_readers_are_active() {
    if !isolated_plugin_data::in_child() {
        return;
    }
    let dir = TestDir::new("cancel-gate");
    let cancel = CancellationToken::new();
    let _reader = COMMIT_GATE.read().await;
    let mut pending = Box::pin(run_apply_edits_with_services(
        json!({"edits":[{"path":"new.txt", "create":"cancelled"}]}),
        dir.path(),
        resident(),
        None,
        EditServices {
            cancel: Some(&cancel),
            ..Default::default()
        },
    ));
    tokio::select! {
        out = &mut pending => panic!("create passed a shared guard: {}", out.text),
        () = wait_for_exclusive_waiter() => {}
    }
    cancel.cancel();
    let out = timeout(WATCHDOG, pending)
        .await
        .expect("cancel gated create");
    assert!(
        out.is_error && out.text.contains("cancelled before commit"),
        "{}",
        out.text
    );
    assert_eq!(
        out.structured_content.expect("cancel state")["effects"],
        "none"
    );
    assert!(COMMIT_GATE.try_read().is_ok());
    assert!(!dir.path().join("new.txt").exists());
}

#[tokio::test]
async fn dropping_mark_during_capture_still_publishes_the_checkpoint() {
    if !isolated_plugin_data::in_child() {
        return;
    }
    static CAPTURING: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static RESUME: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);
    let dir = TestDir::new("detached-mark");
    let (release, resume) = mpsc::channel();
    *RESUME.lock() = Some(resume);
    let mut mark = Box::pin(crate::run_checkpoint_with_evidence(
        json!({"action":"mark", "label":"detached"}),
        dir.path(),
        resident(),
        &[],
        None,
        Some(|_| {
            CAPTURING.notify_one();
            RESUME
                .lock()
                .take()
                .expect("capture once")
                .recv_timeout(WATCHDOG)
                .expect("resume capture");
            b"inventory".to_vec()
        }),
    ));
    tokio::select! {
        out = &mut mark => panic!("mark finished during capture: {}", out.text),
        entered = timeout(WATCHDOG, CAPTURING.notified()) => entered.expect("capture inventory"),
    }
    let reader = COMMIT_GATE.try_read().expect("capture outside the gate");
    drop(mark);
    release.send(()).expect("finish inventory");
    wait_for_exclusive_waiter().await;
    drop(reader);
    let list = run_checkpoint(json!({"action":"list"}), dir.path(), resident()).await;
    assert!(
        !list.is_error
            && list
                .text
                .contains("detached -> t000 [rollback=retained, inventory=stored]"),
        "{}",
        list.text
    );
}

#[test]
fn started_inline_rollback_survives_runtime_shutdown_while_waiting_for_gate() {
    if !isolated_plugin_data::in_child() {
        return;
    }
    let dir = TestDir::new("shutdown-rollback");
    let file = dir.path().join("a.txt");
    fs::write(&file, "seed").expect("seed file");
    let reader = COMMIT_GATE.try_read().expect("hold shared gate");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        // An expired verify deadline takes the synchronous failure path without launching a process.
        let mut pending = Box::pin(run_apply_edits_with_services(
            json!({"edits":[edit("a.txt", "pending")], "verify":"expired", "verify_timeout_ms":1000,
                   "rollback_on_verify_fail":true}),
            dir.path(),
            resident(),
            None,
            EditServices {
                entered_at: Some(Instant::now() - Duration::from_secs(2)),
                ..Default::default()
            },
        ));
        tokio::select! {
            out = &mut pending => panic!("rollback passed a shared guard: {}", out.text),
            () = wait_for_exclusive_waiter() => {}
        }
        assert_eq!(fs::read(&file).expect("committed bytes"), b"pending");
    });
    runtime.shutdown_background();
    drop(reader);
    // FIFO acquisition joins the earlier rollback even after all async tasks are gone.
    let _after = exclusive_commit();
    assert_eq!(fs::read(file).expect("restored bytes"), b"seed");
}

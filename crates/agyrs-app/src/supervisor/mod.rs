//! Thin stdio supervisor implementing blue-green MCP hot-reload and busy-defer handover.

mod codex;
pub mod control;
mod output;
pub mod protocol;
mod proxy;
#[cfg(test)]
mod readme_tests;
pub mod reload_cli;
mod reload_flow;
mod reload_requests;
mod tool_contract;
mod traffic;
pub mod worker;

use agyrs_core::mcp_proto::{
    MAX_MCP_FRAME_BYTES, MCP_OUTPUT_DRAIN_TIMEOUT, MCP_REQUEST_DRAIN_TIMEOUT, ReadFrame, RpcError,
    WireFormat, read_frame,
};
use control::{ControlCommand, SupervisorControl};
use output::{finish_host_writer, write_host_frames};
use protocol::BootstrapState;
use proxy::{ActiveWorker, ProxyCtx, ProxyState, SwapInFlight};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use worker::{
    ProcessWorkerSpawner, WorkerFrame, WorkerIo, WorkerReadEvent, WorkerSpawner,
    spawn_worker_reader,
};

enum HostReadEvent {
    Message(WireFormat, Vec<u8>),
    Invalid(WireFormat, RpcError),
    Error(io::Error),
    Eof,
}

/// Runs the production stdio hot-reload supervisor around `agyrs mcp --hot-reload-worker`.
pub async fn run_supervisor(target_exe: PathBuf, worker_args: Vec<String>) -> io::Result<()> {
    let (_watch, host_exit) = crate::session::observe_host_exit(true);
    let spawner = Arc::new(ProcessWorkerSpawner::new(target_exe.clone(), worker_args));
    let initial_worker = spawner.spawn_worker().await?;
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let plugin_root = spawner.detect_plugin_root();
    let control = match SupervisorControl::start(
        &target_exe,
        plugin_root.as_deref(),
        initial_worker.pid,
        initial_worker.sha256.clone(),
        cmd_tx,
    )
    .await
    {
        Ok(ctrl) => Some(ctrl),
        Err(err) => {
            eprintln!("Warning: failed to start agyrs reload control pipe: {err}");
            None
        }
    };
    run_proxy(
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        spawner,
        initial_worker,
        control,
        cmd_rx,
        host_exit,
    )
    .await
}

/// Core testable supervisor event loop operating over arbitrary Host `AsyncBufRead`/`AsyncWrite`.
pub async fn run_proxy<R, W>(
    mut host_reader: R,
    host_writer: W,
    spawner: Arc<dyn WorkerSpawner>,
    initial_worker: WorkerIo,
    control: Option<SupervisorControl>,
    mut cmd_rx: mpsc::Receiver<ControlCommand>,
    host_exit: CancellationToken,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (host_tx, mut host_rx) = mpsc::channel::<HostReadEvent>(16);
    let input_closed = CancellationToken::new();
    let reader_closed = input_closed.clone();
    let host_reader_task = tokio::spawn(async move {
        let mut buf = Vec::with_capacity(4096);
        loop {
            buf.clear();
            match read_frame(&mut host_reader, &mut buf, MAX_MCP_FRAME_BYTES).await {
                Ok(ReadFrame::Eof) => {
                    reader_closed.cancel();
                    let _ = host_tx.send(HostReadEvent::Eof).await;
                    break;
                }
                Err(err) => {
                    reader_closed.cancel();
                    let _ = host_tx.send(HostReadEvent::Error(err)).await;
                    break;
                }
                Ok(ReadFrame::Invalid(fmt, err)) => {
                    if host_tx
                        .send(HostReadEvent::Invalid(fmt, err))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(ReadFrame::Message(fmt)) => {
                    let bytes = std::mem::take(&mut buf);
                    if host_tx
                        .send(HostReadEvent::Message(fmt, bytes))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let (output_tx, output_rx) = mpsc::channel(16);
    let writer = tokio::spawn(write_host_frames(
        host_writer,
        output_rx,
        input_closed.clone(),
    ));
    let (worker_tx, mut worker_rx) = mpsc::channel::<WorkerReadEvent>(32);
    let initial_reader = spawn_worker_reader(1, initial_worker.stdout, worker_tx.clone());
    let mut ctx = ProxyCtx {
        host_writer: output_tx.clone(),
        pending_output: Default::default(),
        host_input_closed: input_closed.clone(),
        host_format: None,
        spawner,
        control,
        worker_tx,
        active: ActiveWorker {
            generation: 1,
            stdin: Some(initial_worker.stdin),
            pid: initial_worker.pid,
            sha256: initial_worker.sha256,
            file_stamp: initial_worker.file_stamp,
            shutdown: Some(initial_worker.shutdown),
            reader_task: Some(initial_reader),
        },
        next_gen: 1,
        sup_seq: 0,
        outbound_seq: 0,
        first_host_frame: true,
        bootstrap: BootstrapState::default(),
        in_flight_client_reqs: HashSet::new(),
        pending_init_reqs: HashSet::new(),
        pending_tools_list_reqs: HashSet::new(),
        reply_on_cancel_reqs: HashSet::new(),
        outbound_worker_reqs: HashMap::new(),
        pending_host_queue: VecDeque::new(),
        state: ProxyState::Running,
        swap_in_flight: None,
        followup_reloads: Vec::new(),
        pending_versions: VecDeque::new(),
        active_exited_during_swap: false,
        ipc_pause_requested: initial_worker.ipc_starts_paused,
        teardown_tasks: JoinSet::new(),
        last_active_jobs: None,
        last_has_checkpoints: false,
        last_workspace_roots: Vec::new(),
        last_active_roots: Vec::new(),
        last_session_default_root: None,
        last_ambiguous_session_roots: Vec::new(),
        last_checkpoint_sessions: Default::default(),
        last_drift_check: Instant::now(),
        fingerprints: JoinSet::new(),
        crash_times: VecDeque::new(),
    };
    if ctx.active.sha256.is_none()
        && let Some(stamp) = ctx.active.file_stamp
    {
        ctx.start_fingerprint(stamp);
    }

    let worker_input_closed = CancellationToken::new();
    let proxy = async {
        let mut draining = false;
        if ctx.enable_active_ipc().await.is_err() {
            ctx.recover_unexpected_worker_exit().await?;
        }
        loop {
            if !input_closed.is_cancelled() {
                ctx.advance_pending_versions().await?;
            }
            ctx.pump_host_output();
            let has_swap = ctx.swap_in_flight.is_some();
            if draining && !has_swap && ctx.pending_host_queue.is_empty() {
                if ctx.in_flight_client_reqs.is_empty() {
                    break Ok(());
                }
                // Closing the pipe starts the worker's cancellation and rollback grace.
                // Keep its stdout reader alive until the last outstanding reply arrives.
                if ctx.active.stdin.is_some() {
                    ctx.active.close_input(&mut ctx.teardown_tasks);
                    worker_input_closed.cancel();
                }
            }
            let reader_done = ctx.active.reader_task.is_none();
            if reader_done
                && worker_rx.is_empty()
                && !ctx.active_exited_during_swap
                && !matches!(ctx.state, ProxyState::Recovering)
            {
                if has_swap {
                    ctx.active_exited_during_swap = true;
                } else if ctx.active.stdin.is_none() {
                    break Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Worker exited with pending replies",
                    ));
                } else {
                    ctx.recover_unexpected_worker_exit().await?;
                    continue;
                }
            }
            let deadline = ctx.state.deadline().filter(|_| ctx.active.stdin.is_some());
            let has_teardowns = !ctx.teardown_tasks.is_empty();
            let backpressured = !ctx.pending_output.is_empty();
            let pause_host = backpressured && !input_closed.is_cancelled();
            let process_exited = ctx.active.stdin.is_some() && ctx.active.shutdown.is_none();

            tokio::select! {
                ev = host_rx.recv(), if !draining && !pause_host => {
                    match ev {
                        None | Some(HostReadEvent::Eof) => {
                            cmd_rx.close();
                            draining = true;
                            while let Ok(cmd) = cmd_rx.try_recv() {
                                match cmd {
                                    ControlCommand::Reload(req) | ControlCommand::ReloadCodex { request: req, .. } => ctx.followup_reloads.push(req),
                                    ControlCommand::Status(_) => ctx.handle_control_command(cmd).await?,
                                }
                            }
                            // A busy worker may itself be waiting for EOF. Defer the
                            // reload now and flush its queue before closing the pipe.
                            ctx.defer_reload_at_eof().await?;
                        }
                        Some(HostReadEvent::Error(err)) => break Err(err),
                        Some(HostReadEvent::Invalid(fmt, rpc_err)) => {
                            ctx.host_format = Some(fmt);
                            let err_json = json!({
                                "jsonrpc": "2.0",
                                "id": Value::Null,
                                "error": rpc_err.to_json_error(),
                            })
                            .to_string();
                            ctx.send_to_host(err_json)?;
                        }
                        Some(HostReadEvent::Message(fmt, bytes)) => {
                            if !bytes.iter().all(u8::is_ascii_whitespace) {
                                ctx.host_format = Some(fmt);
                            }
                            if let Err(err) = ctx.handle_host_bytes(&bytes).await {
                                break Err(err);
                            }
                        }
                    }
                }
                // EOF wakes us even when ordinary input is backpressured. The host
                // reader can only have its bounded channel left to hand over then.
                () = input_closed.cancelled(), if pause_host => {}
                permit = output_tx.reserve(), if backpressured => {
                    let Ok(permit) = permit else { break Ok(()) };
                    ctx.pending_output.send_next(permit);
                }
                result = async {
                    ctx.active.reader_task.as_mut().expect("live worker reader guarded by !reader_done").await
                }, if !reader_done => {
                    ctx.active.reader_task.take();
                    result.map_err(io::Error::other)?;
                }
                // A dead child may have filled the reader channel before the reader
                // could reach EOF. Observe exit separately and drain in wire order.
                () = async {
                    ctx.active.shutdown.as_mut().expect("child exit watch is enabled only before shutdown is taken").await
                },
                    if backpressured && !reader_done && ctx.active.shutdown.is_some() => {
                    ctx.active.shutdown.take();
                }
                Some(ev) = worker_rx.recv(), if !backpressured || reader_done || process_exited => {
                    if ev.generation != ctx.active.generation || matches!(ctx.state, ProxyState::Recovering) {
                        continue;
                    }
                    match ev.frame {
                        WorkerFrame::Invalid => {}
                        WorkerFrame::Message(bytes) => {
                            if let Err(err) = ctx.handle_worker_bytes(&bytes).await {
                                break Err(err);
                            }
                        }
                    }
                }
                join_res = await_opt_swap(&mut ctx.swap_in_flight), if has_swap => {
                    if let Err(err) = ctx.handle_swap_finished(join_res).await {
                        break Err(err);
                    }
                }
                Some(cmd) = cmd_rx.recv(), if !draining => {
                    if let Err(err) = ctx.handle_control_command(cmd).await {
                        break Err(err);
                    }
                }
                _ = await_opt_deadline(deadline), if deadline.is_some() => {
                    if let Err(err) = ctx.handle_state_deadline().await {
                        break Err(err);
                    }
                }
                Some(result) = ctx.teardown_tasks.join_next(), if has_teardowns => {
                    result.map_err(io::Error::other)?;
                }
                Some(hash) = ctx.fingerprints.join_next(), if !ctx.fingerprints.is_empty() => {
                    if let Ok((generation, stamp, Some(digest))) = hash
                        && generation == ctx.active.generation && !draining
                    {
                        ctx.handle_fingerprint(stamp, digest).await?;
                    }
                    if matches!(ctx.state, ProxyState::CheckingHash { .. })
                        && (ctx.active.sha256.is_some() || ctx.fingerprints.is_empty())
                    {
                        ctx.resolve_hash_check().await?;
                    }
                }
            }
        }
    };
    let loop_res = tokio::select! {
        biased;
        () = host_exit.cancelled() => Ok(()),
        () = output_tx.closed() => Ok(()), // Propagate the writer's transport error below.
        result = proxy => result,
        // Bound queue handover separately so even a slow swap leaves the worker its
        // full request and output drain windows. Each blocked host write has its own cap.
        () = async {
            input_closed.cancelled().await;
            if tokio::time::timeout(reload_flow::DRAIN_QUEUE_TIMEOUT, worker_input_closed.cancelled()).await.is_ok() {
                tokio::time::sleep(MCP_REQUEST_DRAIN_TIMEOUT + MCP_OUTPUT_DRAIN_TIMEOUT).await;
            }
        } => Err(io::Error::new(io::ErrorKind::TimedOut, "Supervisor response drain timed out [effects: unknown]")),
    };

    host_reader_task.abort();
    let pending = std::mem::take(&mut ctx.pending_output);
    let (output_result, shutdown_result) = tokio::join!(
        finish_host_writer(writer, output_tx, pending, host_exit),
        ctx.shutdown()
    );
    shutdown_result.and(output_result).and(loop_res)
}

async fn await_opt_swap(
    swap: &mut Option<SwapInFlight>,
) -> Result<reload_flow::SwapResult, tokio::task::JoinError> {
    match swap.as_mut() {
        Some(in_flight) => (&mut in_flight.task).await,
        None => std::future::pending().await,
    }
}

async fn await_opt_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;

//! Session IPC listener startup, root registration and worker admission.

use super::UnifiedSession;
use agyrs_mcp::ipc::server::{IpcServerHandle, IpcServerOptions, start_ipc_server_for_tools};
use std::sync::Arc;

pub(super) async fn start_listener(
    session: &Arc<UnifiedSession>,
    options: Option<IpcServerOptions>,
) -> Option<IpcServerHandle> {
    if !session.registry.has_code() {
        return None;
    }
    let mut options = options?;
    // A replacement can be discoverable throughout handshake and SHA validation.
    // Close admission before the accept loop starts, including for the first worker.
    options.start_paused |= session.worker_mode;
    if options.plugin_root.is_none() {
        options.plugin_root = session.plugin_root.clone();
    }
    if options.process_creation_100ns.is_none() {
        options.process_creation_100ns =
            agyrs_win32::win32::process_creation_time_100ns(std::process::id());
    }
    if options.on_session_registered.is_none() {
        let session_ref = Arc::clone(session);
        options.on_session_registered = Some(Arc::new(move |roots, _conv_id| {
            let has_verified_client_roots = !session_ref.roots_rx.borrow().is_empty();
            if session_ref.workspace.is_none() && !has_verified_client_roots {
                session_ref.shell.workspace().register_session_roots(roots);
            }
            session_ref.sync_hook_policy_for_roots(roots);
        }));
    }
    match start_ipc_server_for_tools(
        Arc::clone(&session.code),
        session.shell.workspace().subscribe_roots(),
        options,
    )
    .await
    {
        Ok(handle) => {
            session.attach_ipc_in_flight(handle.in_flight_counter());
            if session.worker_mode {
                let _ = session.ipc_accept_pause.set(handle.accept_pause_hook());
            }
            session.attach_ipc_server_roots_sync(handle.server_roots_sync_hook());
            Some(handle)
        }
        Err(err) => {
            eprintln!("Warning: failed to start agyrs session IPC listener: {err}");
            None
        }
    }
}

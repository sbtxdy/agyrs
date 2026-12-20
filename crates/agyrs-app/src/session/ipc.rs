//! Session IPC listener startup and root registration.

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
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("Warning: failed to start agyrs session IPC listener: {err}");
            None
        }
    }
}

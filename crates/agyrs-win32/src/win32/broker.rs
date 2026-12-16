//! Per-user, local-only named pipes for the workspace broker.
use super::handle::{last_os_error, open_process_query, to_wide_null};
use super::pipe_lock::named_pipe_path;
use super::user_sid::{current_user_sid, process_sid};
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};

pub struct BrokerPipe {
    name: String,
    sid: String,
}

impl BrokerPipe {
    /// A broker has multiple owners. Allow only this fixed child to request an independent
    /// lifetime, and only while the host is alone in its own job. Never alter a parent job.
    pub fn launch(canonical_root: &Path) -> io::Result<()> {
        use super::cmd_batch::{
            MAX_WIN32_CMDLINE_UTF16, check_cmdline_utf16_limit, quote_win32_arg,
        };
        use super::handle::OwnedHandle;
        use super::job::ServerJob;
        use windows_sys::Win32::Foundation::FALSE;
        use windows_sys::Win32::System::Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION,
            STARTUPINFOW,
        };

        let exe = std::env::current_exe()?;
        let exe = exe.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let root = canonical_root.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let command = format!(
            "{} {} {}",
            quote_win32_arg(exe),
            Self::WORKER_ARG,
            quote_win32_arg(root)
        );
        check_cmdline_utf16_limit(&command, MAX_WIN32_CMDLINE_UTF16, "workspace broker")?;
        let application = to_wide_null(exe);
        let mut command = to_wide_null(&command);
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        // If this child cannot live independently, the caller must use its local
        // manager. A broker tied to this host would die while a peer still needs it.
        let job = ServerJob::ensure_attached().map_err(io::Error::other)?;
        static SPAWN: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let _lock = SPAWN.lock();
        let _permit = job.broker_launch_permit()?;
        // Setting stdio to NUL alone still lets a worker inherit the host's other
        // pipe handles, keeping a disconnected stdio transport alive until the TTL.
        // SAFETY: Both strings are NUL-terminated, command is writable, and the
        // startup and process structures are valid throughout process creation.
        let ok = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                FALSE,
                CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW,
                ptr::null(),
                ptr::null(),
                &startup,
                &mut process,
            )
        };
        if ok == 0 {
            return Err(last_os_error());
        }
        // SAFETY: The new thread and process handles belong exclusively to this caller.
        drop(unsafe { OwnedHandle::from_raw(process.hThread) });
        // SAFETY: The process runs independently after the last caller handle closes.
        drop(unsafe { OwnedHandle::from_raw(process.hProcess) });
        Ok(())
    }

    pub const WORKER_ARG: &str = "--workspace-broker-worker";

    pub fn new(canonical_root: &Path) -> io::Result<Self> {
        let sid = current_user_sid()?;
        let root = canonical_root.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        Ok(Self {
            name: named_pipe_path(&format!("agyrs-workspace-v1-{sid}-"), root),
            sid,
        })
    }

    pub fn listen(&self, first: bool) -> io::Result<NamedPipeServer> {
        let sddl = to_wide_null(&format!("D:P(A;;GA;;;{})", self.sid));
        let mut descriptor = ptr::null_mut();
        // SAFETY: sddl is NUL terminated and descriptor is a valid out pointer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(last_os_error());
        }
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .reject_remote_clients(true);
        // SAFETY: attrs and its descriptor are valid throughout synchronous pipe creation.
        let result = unsafe {
            options.create_with_security_attributes_raw(&self.name, (&raw mut attrs).cast())
        };
        // SAFETY: The system copies the descriptor, and the conversion allocated it locally.
        unsafe { LocalFree(descriptor) };
        result
    }

    fn verify_peer(&self, pid: u32) -> io::Result<()> {
        let process = open_process_query(pid).ok_or_else(last_os_error)?;
        if process_sid(process.as_raw())? != self.sid {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    pub fn verify_client(&self, server: &NamedPipeServer) -> io::Result<()> {
        let mut pid = 0;
        // SAFETY: server owns this connected pipe handle and pid is writable.
        if unsafe { GetNamedPipeClientProcessId(server.as_raw_handle(), &mut pid) } == 0 {
            return Err(last_os_error());
        }
        self.verify_peer(pid)
    }

    /// Verify the owner before disclosing any workspace or request data.
    pub fn open(&self) -> io::Result<NamedPipeClient> {
        let client = ClientOptions::new().open(&self.name)?;
        let mut pid = 0;
        // SAFETY: client owns the pipe handle and pid is writable.
        if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle(), &mut pid) } == 0 {
            return Err(last_os_error());
        }
        self.verify_peer(pid)?;
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn broker_checks_both_peers_and_elects_one_listener() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut endpoint = BrokerPipe::new(&root).expect("user SID");
        assert!(endpoint.sid.starts_with("S-1-"));
        let server = endpoint.listen(true).expect("first listener");
        assert!(endpoint.listen(true).is_err());
        let _client = endpoint.open().expect("same SID server");
        server.connect().await.expect("connected");
        endpoint.verify_client(&server).expect("same SID client");
        let _next = endpoint.listen(false).expect("next listener");
        endpoint.sid = "S-1-0-0".to_string();
        assert_eq!(
            endpoint
                .verify_client(&server)
                .expect_err("foreign client")
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            endpoint.open().expect_err("foreign server").kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}

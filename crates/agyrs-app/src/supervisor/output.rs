//! One FIFO writer per host transport. A blocked stdout must not hold up worker EOF.

use super::protocol::{jsonrpc_error_frame, request_id_to_value, write_framed};
use agyrs_core::mcp_proto::{MCP_OUTPUT_DRAIN_TIMEOUT, RequestIdKey, WireFormat};
use std::collections::VecDeque;
use std::io;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(super) type HostFrame = (WireFormat, String);

// Ordinary input is backpressured as soon as a frame cannot enter the writer.
// Leave room for the two readers' bounded tails (32 + 16), control notifications
// and terminal errors. A dead process may also have unread bytes in its OS pipe.
const MAX_PENDING_OUTPUTS: usize = 64;

enum Output {
    Frame(HostFrame),
    Errors {
        format: WireFormat,
        ids: std::vec::IntoIter<RequestIdKey>,
        code: i64,
        message: &'static str,
    },
}

#[derive(Default)]
pub(super) struct PendingOutput(VecDeque<Output>);

impl PendingOutput {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn push(&mut self, item: Output) -> io::Result<()> {
        if self.0.len() >= MAX_PENDING_OUTPUTS {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Supervisor output backlog exhausted while draining [effects: unknown]",
            ));
        }
        self.0.push_back(item);
        Ok(())
    }

    pub(super) fn frame(&mut self, frame: HostFrame) -> io::Result<()> {
        self.push(Output::Frame(frame))
    }

    // Retain only the IDs already tracked by the proxy. Even a large failed batch
    // produces just one JSON error at a time, after reserving a writer slot.
    pub(super) fn errors(
        &mut self,
        format: WireFormat,
        ids: Vec<RequestIdKey>,
        code: i64,
        message: &'static str,
    ) -> io::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.push(Output::Errors {
            format,
            ids: ids.into_iter(),
            code,
            message,
        })
    }

    pub(super) fn send_next(&mut self, permit: mpsc::Permit<'_, HostFrame>) {
        match self.0.pop_front().expect("pending host output") {
            Output::Frame(frame) => permit.send(frame),
            Output::Errors {
                format,
                mut ids,
                code,
                message,
            } => {
                let key = ids.next().expect("non-empty error batch");
                permit.send((
                    format,
                    jsonrpc_error_frame(&request_id_to_value(&key), code, message),
                ));
                if ids.len() != 0 {
                    self.0.push_front(Output::Errors {
                        format,
                        ids,
                        code,
                        message,
                    });
                }
            }
        }
    }
}

fn drain_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Supervisor output drain timed out [effects: unknown]",
    )
}

pub(super) async fn write_host_frames<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut frames: mpsc::Receiver<HostFrame>,
    input_closed: CancellationToken,
) -> io::Result<()> {
    while let Some((format, json)) = frames.recv().await {
        // Start the cap at EOF even for a write that was already blocked. The worker
        // may still be rolling back, so time spent waiting for a frame is excluded.
        tokio::select! {
            biased;
            result = write_framed(&mut writer, format, json) => result?,
            () = async {
                input_closed.cancelled().await;
                tokio::time::sleep(MCP_OUTPUT_DRAIN_TIMEOUT).await;
            } => return Err(drain_timeout()),
        }
    }
    Ok(())
}

/// The producer has finished. Drain buffered frames, including the final reply or error.
pub(super) async fn finish_host_writer(
    mut writer: JoinHandle<io::Result<()>>,
    sender: mpsc::Sender<HostFrame>,
    mut pending: PendingOutput,
    host_exit: CancellationToken,
) -> io::Result<()> {
    let drain = async {
        while !pending.is_empty() {
            let Ok(permit) = sender.reserve().await else {
                break;
            };
            pending.send_next(permit);
        }
        drop(sender);
        (&mut writer).await.map_err(io::Error::other)?
    };
    tokio::select! {
        biased;
        () = host_exit.cancelled() => {
            writer.abort();
            Ok(())
        }
        result = tokio::time::timeout(MCP_OUTPUT_DRAIN_TIMEOUT, drain) => {
            match result {
                Ok(output) => output,
                Err(_) => {
                    writer.abort();
                    Err(drain_timeout())
                }
            }
        }
    }
}

//! Windows single-binary MCP, CLI and Antigravity hook entry point.

#[cfg(not(windows))]
compile_error!("agyrs only supports Windows.");

mod edit_backend;
mod guides;
mod options;
mod registry;
mod session;
mod session_helpers;
mod supervisor;
mod ui_apps;
mod ui_dispatch;
mod windows;

fn main() {
    windows::run(std::env::args().skip(1).collect())
}

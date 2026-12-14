//! Windows single-binary MCP, CLI and lifecycle hook entry point.

#[cfg(not(windows))]
compile_error!("agyrs only supports Windows.");

mod codex_startup;
mod edit_backend;
mod guides;
mod options;
mod registry;
mod session;
mod session_helpers;
mod supervisor;
mod windows;

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    codex_startup::configure(args.first().map(String::as_str));
    windows::run(args)
}

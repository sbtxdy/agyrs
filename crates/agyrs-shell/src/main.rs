#![deny(unsafe_code)]

#[cfg(not(windows))]
compile_error!("agyrs-shell only supports Windows.");

fn main() {
    use agyrs_shell::cli::{self, CliAction};
    use agyrs_shell::mcp;
    use agyrs_shell::shared::PACKAGE_NAME;
    use agyrs_shell::win32;
    use std::io::Write;

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(win32::CONSOLE_BREAK_HELPER_ARG) {
        std::process::exit(win32::run_console_break_helper(&args));
    }

    win32::suppress_wer_dialogs();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to start tokio runtime");

    let exit_code = if args.is_empty() {
        if let Err(err) = rt.block_on(mcp::run_stdio_server()) {
            eprintln!("[{PACKAGE_NAME}] stdio server error: {err}");
            1
        } else {
            0
        }
    } else {
        match rt.block_on(cli::run_cli(args)) {
            CliAction::ServeMcp { filter, workspace } => {
                if let Err(err) = rt.block_on(mcp::run_stdio_server_with_options(filter, workspace))
                {
                    eprintln!("[{PACKAGE_NAME}] stdio server error: {err}");
                    1
                } else {
                    0
                }
            }
            CliAction::Exit(code) => code,
        }
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(exit_code);
}

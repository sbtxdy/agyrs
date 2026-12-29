//! Pre-commit external formatter runner (stdin -> stdout) with 10s watchdog and encoding/EOL preservation.

use crate::types::{MAX_EDIT_FILE_BYTES, PlannedWrite};
use agyrs_core::encoding::{
    DetectedEncoding, RequestedEncoding, decode_text_buffer_with_gb_fallback,
    encode_text_buffer_strict,
};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, strip_windows_verbatim};
use rayon::prelude::*;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

mod preverify;
pub(crate) use preverify::prepare_preverified_format;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const FORMATTER_TIMEOUT: Duration = Duration::from_secs(10);
const FORMATTER_IO_DRAIN_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_FORMATTER_STDERR_BYTES: u64 = 8 * 1024;
const MAX_FORMAT_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_EDITION_ANCESTOR_DEPTH: usize = 16;
const RUST_EDITION_WHITELIST: &[&str] = &["2015", "2018", "2021", "2024"];

struct FormatterCommand {
    label: &'static str,
    program: OsString,
    args: Vec<OsString>,
    fallbacks: Vec<(OsString, Vec<OsString>, &'static str)>,
    fallback_on_nonzero_exit: bool,
}

enum RunFormatterResult {
    Formatted(Vec<u8>),
    Skipped(String),
}

enum SingleCommandOutcome {
    Formatted(Vec<u8>),
    NonZeroExit(String),
    Skipped(String),
}

fn clean_cli_path(path: &Path) -> PathBuf {
    strip_windows_verbatim(path.to_path_buf())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CargoSection {
    Package,
    WorkspacePackage,
    Other,
}

enum CargoEditionSpec {
    Literal(String),
    Invalid,
    WorkspaceInherit,
}

#[derive(Default)]
struct ParsedCargoToml {
    has_package: bool,
    package_edition: Option<CargoEditionSpec>,
    workspace_edition: Option<CargoEditionSpec>,
}

fn read_small_config(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FORMAT_CONFIG_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn rustfmt_config_sets_edition(path: &Path) -> bool {
    let Some(raw) = read_small_config(path) else {
        return false;
    };
    for (idx, line) in raw.lines().enumerate() {
        let line = if idx == 0 {
            line.trim_start_matches('\u{FEFF}')
        } else {
            line
        };
        let code = agyrs_core::toml::strip_toml_comment(line).trim();
        if code.is_empty() {
            continue;
        }
        if let Some((lhs, _)) = code.split_once('=')
            && lhs.trim() == "edition"
        {
            return true;
        }
    }
    false
}

fn parse_cargo_edition_spec(raw_rhs: &str) -> CargoEditionSpec {
    let rhs = raw_rhs.trim();
    if let Some(inner) = agyrs_core::toml::parse_toml_string(rhs) {
        if RUST_EDITION_WHITELIST.contains(&inner.as_str()) {
            return CargoEditionSpec::Literal(inner);
        }
        return CargoEditionSpec::Invalid;
    }
    if let Some(table) = rhs.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        for entry in table.split(',') {
            if let Some((k, v)) = entry.split_once('=')
                && k.trim() == "workspace"
                && v.trim() == "true"
            {
                return CargoEditionSpec::WorkspaceInherit;
            }
        }
    }
    CargoEditionSpec::Invalid
}

fn parse_cargo_toml_editions(path: &Path) -> Option<ParsedCargoToml> {
    let raw = read_small_config(path)?;
    let mut parsed = ParsedCargoToml::default();
    let mut section = CargoSection::Other;

    for (idx, line) in raw.lines().enumerate() {
        let line = if idx == 0 {
            line.trim_start_matches('\u{FEFF}')
        } else {
            line
        };
        let code = agyrs_core::toml::strip_toml_comment(line).trim();
        if code.is_empty() {
            continue;
        }
        if code.starts_with("[[") {
            section = CargoSection::Other;
            continue;
        }
        if let Some(inner) = code.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let header = inner.trim();
            if header == "package" {
                section = CargoSection::Package;
                parsed.has_package = true;
            } else if let Some((a, b)) = header.split_once('.')
                && a.trim() == "workspace"
                && b.trim() == "package"
            {
                section = CargoSection::WorkspacePackage;
            } else {
                section = CargoSection::Other;
            }
            continue;
        }
        let Some((raw_lhs, raw_rhs)) = code.split_once('=') else {
            continue;
        };
        let lhs = raw_lhs.trim();
        match section {
            CargoSection::Package => {
                if parsed.package_edition.is_none() {
                    if lhs == "edition" {
                        parsed.package_edition = Some(parse_cargo_edition_spec(raw_rhs));
                    } else if let Some((a, b)) = lhs.split_once('.')
                        && a.trim() == "edition"
                        && b.trim() == "workspace"
                    {
                        parsed.package_edition = Some(if raw_rhs.trim() == "true" {
                            CargoEditionSpec::WorkspaceInherit
                        } else {
                            CargoEditionSpec::Invalid
                        });
                    }
                }
            }
            CargoSection::WorkspacePackage => {
                if parsed.workspace_edition.is_none() && lhs == "edition" {
                    parsed.workspace_edition = Some(parse_cargo_edition_spec(raw_rhs));
                }
            }
            CargoSection::Other => {}
        }
    }
    Some(parsed)
}

fn workspace_ancestors(target_path: &Path, workspace_root: &Path) -> impl Iterator<Item = PathBuf> {
    let boundary = canonicalize_best_effort(workspace_root);
    let abs_target = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        boundary.join(target_path)
    };
    let start = abs_target.parent().map(canonicalize_best_effort);
    std::iter::successors(start, |dir| dir.parent().map(Path::to_path_buf))
        .take_while(move |dir| rel_posix_under(&boundary, dir).is_some())
}

fn rust_ancestor_dirs(target_path: &Path, workspace_root: &Path) -> Vec<PathBuf> {
    workspace_ancestors(target_path, workspace_root)
        .take(MAX_EDITION_ANCESTOR_DEPTH)
        .collect()
}

fn find_nearest_rustfmt_config_in(ancestors: &[PathBuf]) -> Option<PathBuf> {
    for dir in ancestors {
        for cfg_name in ["rustfmt.toml", ".rustfmt.toml"] {
            let cfg_path = dir.join(cfg_name);
            if cfg_path.is_file() {
                return Some(clean_cli_path(&cfg_path));
            }
        }
    }
    None
}

fn find_nearest_rustfmt_config(target_path: &Path, workspace_root: &Path) -> Option<PathBuf> {
    let ancestors = rust_ancestor_dirs(target_path, workspace_root);
    find_nearest_rustfmt_config_in(&ancestors)
}

fn detect_rust_edition(target_path: &Path, workspace_root: &Path) -> Option<String> {
    let ancestors = rust_ancestor_dirs(target_path, workspace_root);
    if find_nearest_rustfmt_config_in(&ancestors)
        .as_deref()
        .is_some_and(rustfmt_config_sets_edition)
    {
        return None;
    }

    for (idx, dir) in ancestors.iter().enumerate() {
        let cargo_path = dir.join("Cargo.toml");
        if !cargo_path.is_file() {
            continue;
        }
        let Some(parsed) = parse_cargo_toml_editions(&cargo_path) else {
            continue;
        };
        if !parsed.has_package {
            continue;
        }
        return match parsed.package_edition {
            Some(CargoEditionSpec::Literal(ed)) => Some(ed),
            Some(CargoEditionSpec::Invalid) | None => None,
            Some(CargoEditionSpec::WorkspaceInherit) => {
                match parsed.workspace_edition {
                    Some(CargoEditionSpec::Literal(ed)) => return Some(ed),
                    Some(CargoEditionSpec::Invalid | CargoEditionSpec::WorkspaceInherit) => {
                        return None;
                    }
                    None => {}
                }
                for anc in &ancestors[idx + 1..] {
                    let anc_cargo = anc.join("Cargo.toml");
                    if anc_cargo.is_file()
                        && let Some(anc_parsed) = parse_cargo_toml_editions(&anc_cargo)
                        && let Some(ws_ed) = anc_parsed.workspace_edition
                    {
                        return match ws_ed {
                            CargoEditionSpec::Literal(ed) => Some(ed),
                            CargoEditionSpec::Invalid | CargoEditionSpec::WorkspaceInherit => None,
                        };
                    }
                }
                None
            }
        };
    }
    None
}

enum JsFormatter {
    Biome,
    Prettier,
}

fn configured_js_formatter(target_path: &Path, workspace_root: &Path) -> Option<JsFormatter> {
    const PRETTIER_CONFIGS: &[&str] = &[
        ".prettierrc",
        ".prettierrc.json",
        ".prettierrc.json5",
        ".prettierrc.yaml",
        ".prettierrc.yml",
        ".prettierrc.toml",
        ".prettierrc.js",
        ".prettierrc.cjs",
        ".prettierrc.mjs",
        ".prettierrc.ts",
        ".prettierrc.cts",
        ".prettierrc.mts",
        "prettier.config.js",
        "prettier.config.cjs",
        "prettier.config.mjs",
        "prettier.config.ts",
        "prettier.config.cts",
        "prettier.config.mts",
    ];
    for dir in workspace_ancestors(target_path, workspace_root) {
        // Preserve the Biome default on ties at the same project level.
        if dir.join("biome.json").is_file() || dir.join("biome.jsonc").is_file() {
            return Some(JsFormatter::Biome);
        }
        if PRETTIER_CONFIGS.iter().any(|name| dir.join(name).is_file()) {
            return Some(JsFormatter::Prettier);
        }
        if let Some(raw) = read_small_config(&dir.join("package.json"))
            && let Ok(manifest) =
                serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
            && matches!(
                manifest.get("prettier"),
                Some(serde_json::Value::Object(_) | serde_json::Value::String(_))
            )
        {
            return Some(JsFormatter::Prettier);
        }
    }
    None
}

fn select_js_formatter(target: &Path, root: &Path, markdown: bool) -> FormatterCommand {
    let path = clean_cli_path(target).into_os_string();
    let biome_args = vec!["format".into(), "--stdin-file-path".into(), path.clone()];
    let prettier_args = vec!["--stdin-filepath".into(), path];
    let local_bin = root.join("node_modules").join(".bin");
    let local_biome = ["biome.exe", "biome.cmd"]
        .into_iter()
        .map(|name| clean_cli_path(&local_bin.join(name)))
        .find(|path| path.is_file());
    let local_prettier = clean_cli_path(&local_bin.join("prettier.cmd"));
    let has_prettier = local_prettier.is_file();
    let prettier_program = if has_prettier {
        local_prettier.into_os_string()
    } else {
        "prettier.cmd".into()
    };
    let configured = configured_js_formatter(target, root);
    if matches!(configured, Some(JsFormatter::Prettier)) {
        return FormatterCommand {
            label: "prettier",
            program: prettier_program,
            args: prettier_args,
            fallbacks: local_biome
                .map(|path| (path.into_os_string(), biome_args.clone(), "biome"))
                .into_iter()
                .chain([
                    ("biome.exe".into(), biome_args.clone(), "biome"),
                    ("biome.cmd".into(), biome_args, "biome"),
                ])
                .collect(),
            fallback_on_nonzero_exit: false,
        };
    }
    if configured.is_none() && has_prettier && local_biome.is_none() {
        return FormatterCommand {
            label: "prettier",
            program: prettier_program,
            args: prettier_args,
            fallbacks: Vec::new(),
            fallback_on_nonzero_exit: false,
        };
    }
    if let Some(program) = local_biome {
        let mut fallbacks = Vec::new();
        if markdown {
            if has_prettier {
                fallbacks.push((prettier_program, prettier_args.clone(), "prettier"));
            }
            fallbacks.push(("prettier.cmd".into(), prettier_args, "prettier"));
        }
        return FormatterCommand {
            label: "biome",
            program: program.into_os_string(),
            args: biome_args,
            fallbacks,
            fallback_on_nonzero_exit: markdown,
        };
    }
    FormatterCommand {
        label: "biome",
        program: "biome.exe".into(),
        args: biome_args.clone(),
        fallbacks: vec![
            ("biome.cmd".into(), biome_args, "biome"),
            (prettier_program, prettier_args, "prettier"),
        ],
        fallback_on_nonzero_exit: markdown,
    }
}

fn select_formatter(target_path: &Path, workspace_root: &Path) -> Option<FormatterCommand> {
    let ext = target_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;
    let abs_clean = clean_cli_path(target_path);
    match ext.as_str() {
        "rs" => {
            let mut args = Vec::new();
            if let Some(cfg_path) = find_nearest_rustfmt_config(target_path, workspace_root) {
                args.push(OsString::from("--config-path"));
                args.push(cfg_path.into_os_string());
            }
            if let Some(edition) = detect_rust_edition(target_path, workspace_root) {
                args.push(OsString::from("--edition"));
                args.push(OsString::from(edition));
            }
            args.push(OsString::from("--emit"));
            args.push(OsString::from("stdout"));
            Some(FormatterCommand {
                label: "rustfmt",
                program: OsString::from("rustfmt"),
                args,
                fallbacks: Vec::new(),
                fallback_on_nonzero_exit: false,
            })
        }
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "json" | "jsonc" | "css"
        | "md" | "mdx" => Some(select_js_formatter(
            target_path,
            workspace_root,
            matches!(ext.as_str(), "md" | "mdx"),
        )),
        "py" => Some(FormatterCommand {
            label: "ruff",
            program: OsString::from("ruff"),
            args: vec![
                OsString::from("format"),
                OsString::from("--stdin-filename"),
                abs_clean.into_os_string(),
                OsString::from("-"),
            ],
            fallbacks: Vec::new(),
            fallback_on_nonzero_exit: false,
        }),
        "go" => Some(FormatterCommand {
            label: "gofmt",
            program: OsString::from("gofmt"),
            args: Vec::new(),
            fallbacks: Vec::new(),
            fallback_on_nonzero_exit: false,
        }),
        _ => None,
    }
}

fn kill_process_tree_sync(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

enum ChildWaitOutcome {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

#[derive(Clone, Copy)]
struct RunCommandOptions<'a> {
    timeout: Duration,
    drain_timeout: Duration,
    cancel: Option<&'a CancellationToken>,
}

fn format_timeout_label(timeout: Duration) -> String {
    if timeout >= Duration::from_secs(1) && timeout.subsec_millis() == 0 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{}ms", timeout.as_millis())
    }
}

fn recv_bounded<T>(rx: Option<std::sync::mpsc::Receiver<T>>, deadline: Instant) -> Option<T> {
    let rx = rx?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        rx.try_recv().ok()
    } else {
        rx.recv_timeout(remaining).ok()
    }
}

fn wait_child_with_timeout(
    child: &mut Child,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> io::Result<ChildWaitOutcome> {
    let deadline = Instant::now() + timeout;
    let mut backoff = Duration::from_millis(2);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(ChildWaitOutcome::Exited(status));
        }
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            let pid = child.id();
            kill_process_tree_sync(pid);
            let _ = child.kill();
            let _ = child.wait();
            return Ok(ChildWaitOutcome::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            let pid = child.id();
            kill_process_tree_sync(pid);
            let _ = child.kill();
            let _ = child.wait();
            return Ok(ChildWaitOutcome::TimedOut);
        }
        let sleep_for = backoff.min(deadline.saturating_duration_since(now));
        std::thread::sleep(sleep_for);
        backoff = backoff.saturating_mul(2).min(Duration::from_millis(25));
    }
}

fn run_single_command_with_options(
    program: &OsString,
    args: &[OsString],
    label: &str,
    workspace_root: &Path,
    utf8_input: &str,
    options: RunCommandOptions<'_>,
) -> Result<SingleCommandOutcome, io::Error> {
    if options.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Ok(SingleCommandOutcome::Skipped(format!("{label} cancelled")));
    }
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(workspace_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn()?;
    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdin_bytes = utf8_input.as_bytes().to_vec();
    let stdin_rx = stdin_pipe.map(|mut pipe| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = pipe.write_all(&stdin_bytes);
            let _ = pipe.flush();
            drop(pipe);
            let _ = tx.send(());
        });
        rx
    });
    let stdout_rx = stdout_pipe.map(|pipe| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.take(MAX_EDIT_FILE_BYTES + 1).read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
        rx
    });
    let stderr_rx = stderr_pipe.map(|pipe| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.take(MAX_FORMATTER_STDERR_BYTES).read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
        rx
    });

    let wait_res = wait_child_with_timeout(&mut child, options.timeout, options.cancel);
    let drain_deadline = Instant::now() + options.drain_timeout;

    match wait_res {
        Ok(ChildWaitOutcome::Cancelled) => {
            Ok(SingleCommandOutcome::Skipped(format!("{label} cancelled")))
        }
        Ok(ChildWaitOutcome::TimedOut) => {
            let _ = recv_bounded(stdout_rx, drain_deadline);
            let _ = recv_bounded(stderr_rx, drain_deadline);
            let _ = recv_bounded(stdin_rx, drain_deadline);
            Ok(SingleCommandOutcome::Skipped(format!(
                "{label} timed out after {}",
                format_timeout_label(options.timeout)
            )))
        }
        Ok(ChildWaitOutcome::Exited(status)) if status.success() => {
            let stdout = recv_bounded(stdout_rx, drain_deadline);
            let _ = recv_bounded(stderr_rx, drain_deadline);
            let _ = recv_bounded(stdin_rx, drain_deadline);
            let Some(stdout) = stdout else {
                return Ok(SingleCommandOutcome::Skipped(format!(
                    "{label} stdout drain timed out"
                )));
            };
            if stdout.is_empty() {
                Ok(SingleCommandOutcome::Skipped(format!(
                    "{label} returned empty stdout"
                )))
            } else if stdout.len() as u64 > MAX_EDIT_FILE_BYTES {
                Ok(SingleCommandOutcome::Skipped(format!(
                    "{label} output exceeds size limit"
                )))
            } else {
                Ok(SingleCommandOutcome::Formatted(stdout))
            }
        }
        Ok(ChildWaitOutcome::Exited(status)) => {
            let stderr = recv_bounded(stderr_rx, drain_deadline).unwrap_or_default();
            let _ = recv_bounded(stdout_rx, drain_deadline);
            let _ = recv_bounded(stdin_rx, drain_deadline);
            let code = status
                .code()
                .map_or_else(|| "signal".to_string(), |c| format!("exit {c}"));
            let detail = String::from_utf8_lossy(&stderr);
            let first_line = detail.lines().next().map(str::trim).unwrap_or("");
            if first_line.is_empty() {
                Ok(SingleCommandOutcome::NonZeroExit(format!("{label} {code}")))
            } else {
                Ok(SingleCommandOutcome::NonZeroExit(format!(
                    "{label} {code}: {first_line}"
                )))
            }
        }
        Err(err) => {
            let _ = recv_bounded(stdout_rx, drain_deadline);
            let _ = recv_bounded(stderr_rx, drain_deadline);
            let _ = recv_bounded(stdin_rx, drain_deadline);
            Ok(SingleCommandOutcome::Skipped(format!(
                "{label} wait failed: {err}"
            )))
        }
    }
}

fn execute_formatter_with_options(
    spec: &FormatterCommand,
    workspace_root: &Path,
    utf8_input: &str,
    options: RunCommandOptions<'_>,
) -> (RunFormatterResult, &'static str) {
    if options.cancel.is_some_and(CancellationToken::is_cancelled) {
        return (
            RunFormatterResult::Skipped(format!("{} cancelled", spec.label)),
            spec.label,
        );
    }
    let clean_ws = clean_cli_path(workspace_root);
    let mut missing_labels: Vec<&'static str> = Vec::new();
    let mut last_nonzero: Option<(String, &'static str)> = None;
    let mut skip_label_after_nonzero: Option<&'static str> = None;

    let candidates = std::iter::once((&spec.program, spec.args.as_slice(), spec.label)).chain(
        spec.fallbacks
            .iter()
            .map(|(prog, args, label)| (prog, args.as_slice(), *label)),
    );

    for (idx, (program, args, label)) in candidates.enumerate() {
        if options.cancel.is_some_and(CancellationToken::is_cancelled) {
            return (
                RunFormatterResult::Skipped(format!("{label} cancelled")),
                label,
            );
        }
        if skip_label_after_nonzero == Some(label) {
            continue;
        }
        match run_single_command_with_options(program, args, label, &clean_ws, utf8_input, options)
        {
            Ok(SingleCommandOutcome::Formatted(bytes)) => {
                return (RunFormatterResult::Formatted(bytes), label);
            }
            Ok(SingleCommandOutcome::Skipped(reason)) => {
                return (RunFormatterResult::Skipped(reason), label);
            }
            Ok(SingleCommandOutcome::NonZeroExit(reason)) => {
                if spec.fallback_on_nonzero_exit && label == spec.label {
                    last_nonzero = Some((reason, label));
                    skip_label_after_nonzero = Some(label);
                    continue;
                }
                return (RunFormatterResult::Skipped(reason), label);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if !missing_labels.contains(&label) {
                    missing_labels.push(label);
                }
            }
            Err(err) => {
                let msg = if idx == 0 {
                    format!("{label} spawn failed: {err}")
                } else {
                    format!("{label} failed: {err}")
                };
                return (RunFormatterResult::Skipped(msg), label);
            }
        }
    }

    if let Some((reason, label)) = last_nonzero {
        (RunFormatterResult::Skipped(reason), label)
    } else {
        (
            RunFormatterResult::Skipped(format!("{} not found", missing_labels.join(" / "))),
            spec.label,
        )
    }
}

fn execute_formatter(
    spec: &FormatterCommand,
    workspace_root: &Path,
    utf8_input: &str,
    cancel: Option<&CancellationToken>,
) -> (RunFormatterResult, &'static str) {
    execute_formatter_with_options(
        spec,
        workspace_root,
        utf8_input,
        RunCommandOptions {
            timeout: FORMATTER_TIMEOUT,
            drain_timeout: FORMATTER_IO_DRAIN_TIMEOUT,
            cancel,
        },
    )
}

fn detect_dominant_eol(text: &str) -> &'static str {
    let bytes = text.as_bytes();
    let mut crlf = 0usize;
    let mut lf = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if i > 0 && bytes[i - 1] == b'\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
    }
    if crlf > lf { "\r\n" } else { "\n" }
}

fn count_lines_normalized(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed.is_empty() {
        1
    } else {
        trimmed.bytes().filter(|&b| b == b'\n').count() + 1
    }
}

fn requested_encoding_hint(encoding: DetectedEncoding) -> RequestedEncoding {
    match encoding {
        DetectedEncoding::Utf8 => RequestedEncoding::Auto,
        DetectedEncoding::Utf16Le => RequestedEncoding::Utf16Le,
        DetectedEncoding::Utf16Be => RequestedEncoding::Utf16Be,
        DetectedEncoding::Gb18030 => RequestedEncoding::Gb18030,
    }
}

fn effective_format_root<'a>(
    target_path: &Path,
    workspace_root: &'a Path,
    extra_roots: &'a [PathBuf],
) -> &'a Path {
    let abs_target = if target_path.is_absolute() {
        canonicalize_best_effort(target_path)
    } else {
        canonicalize_best_effort(&workspace_root.join(target_path))
    };
    let canon_ws = canonicalize_best_effort(workspace_root);
    if rel_posix_under(&canon_ws, &abs_target).is_some() {
        return workspace_root;
    }
    extra_roots
        .iter()
        .filter_map(|r| {
            let canon_r = canonicalize_best_effort(r);
            rel_posix_under(&canon_r, &abs_target)
                .map(|_| (r.as_path(), canon_r.components().count()))
        })
        .max_by_key(|(_, depth)| *depth)
        .map_or(workspace_root, |(root, _)| root)
}

fn format_single_plan(
    plan: &mut PlannedWrite,
    workspace_root: &Path,
    extra_roots: &[PathBuf],
    cancel: Option<&CancellationToken>,
) -> bool {
    if plan.is_delete() || plan.is_no_op || plan.restore_link.is_some() {
        return false;
    }
    if plan.is_rename() && !plan.replace_symlink_entry && plan.source.symlink_target().is_some() {
        return false;
    }
    if plan.is_rename() && plan.hunk_count == 0 {
        return false;
    }

    let target_path = plan.effective_path();
    let effective_root = effective_format_root(target_path, workspace_root, extra_roots);
    let Some(spec) = select_formatter(target_path, effective_root) else {
        return false;
    };

    let Some(input) = format_input(plan) else {
        return false;
    };
    let (outcome, label) = execute_formatter(&spec, effective_root, &input.text, cancel);
    let result = match outcome {
        RunFormatterResult::Formatted(bytes) => {
            formatted_text(&bytes, label).and_then(|body| apply_formatted(plan, input, label, body))
        }
        RunFormatterResult::Skipped(reason) => Err(reason),
    };
    result.unwrap_or_else(|reason| {
        plan.match_notes.push(format!("format: skipped ({reason})"));
        false
    })
}

struct FormatInput {
    text: String,
    encoding: DetectedEncoding,
    has_bom: bool,
    eol: &'static str,
}

fn format_input(plan: &PlannedWrite) -> Option<FormatInput> {
    let orig_decoded = plan.source.bytes().and_then(|orig| {
        decode_text_buffer_with_gb_fallback(orig, &plan.rel_path, RequestedEncoding::Auto, true)
            .ok()
    });
    let hint = orig_decoded.as_ref().map_or(RequestedEncoding::Auto, |d| {
        requested_encoding_hint(d.encoding)
    });
    let new_decoded =
        decode_text_buffer_with_gb_fallback(&plan.new_bytes, &plan.rel_path, hint, true).ok()?;

    let (target_encoding, target_has_bom) = match orig_decoded.as_ref() {
        Some(orig) => (orig.encoding, orig.has_bom),
        None => (new_decoded.encoding, new_decoded.has_bom),
    };
    let target_eol = if new_decoded.raw_content.contains('\n') {
        detect_dominant_eol(&new_decoded.raw_content)
    } else if let Some(orig) = orig_decoded.as_ref() {
        detect_dominant_eol(&orig.raw_content)
    } else {
        "\n"
    };
    let utf8_input = if new_decoded.raw_content.as_bytes().contains(&b'\r') {
        new_decoded.raw_content.replace("\r\n", "\n")
    } else {
        new_decoded.raw_content
    };
    Some(FormatInput {
        text: utf8_input,
        encoding: target_encoding,
        has_bom: target_has_bom,
        eol: target_eol,
    })
}

fn formatted_text<'a>(bytes: &'a [u8], label: &str) -> Result<&'a str, String> {
    let raw =
        std::str::from_utf8(bytes).map_err(|_| format!("{label} emitted non-UTF-8 output"))?;
    Ok(raw.strip_prefix('\u{FEFF}').unwrap_or(raw))
}

fn apply_formatted(
    plan: &mut PlannedWrite,
    input: FormatInput,
    tool_label: &str,
    formatted_body: &str,
) -> Result<bool, String> {
    let formatted_norm = if formatted_body.as_bytes().contains(&b'\r') {
        formatted_body.replace("\r\n", "\n")
    } else {
        formatted_body.to_string()
    };
    let crlf;
    let formatted_with_eol = if input.eol == "\r\n" {
        crlf = formatted_norm.replace('\n', "\r\n");
        &crlf
    } else {
        &formatted_norm
    };
    let encoded = encode_text_buffer_strict(
        formatted_with_eol,
        input.encoding,
        input.has_bom,
        &plan.rel_path,
    )
    .map_err(|err| format!("re-encode failed: {err}"))?;

    // UTF-16, BOM and CRLF can expand stdout past the rollback read limit.
    if encoded.len() as u64 > MAX_EDIT_FILE_BYTES {
        return Err(format!(
            "{tool_label} output exceeds size limit after re-encoding"
        ));
    }
    let changed = plan.new_bytes != encoded;
    plan.new_bytes = encoded;
    let old_lines = plan
        .diff_old_text
        .as_deref()
        .map_or(0, count_lines_normalized) as isize;
    plan.line_delta = count_lines_normalized(&formatted_norm) as isize - old_lines;
    plan.diff_new_text = Some(formatted_norm);
    if plan.is_write() && plan.source.bytes() == Some(plan.new_bytes.as_slice()) {
        plan.is_no_op = true;
    }
    plan.match_notes.push(format!("formatted: {tool_label}"));
    Ok(changed)
}

/// Runs best-effort pre-commit formatting on planned non-delete text writes outside any file locks.
/// Returns whether the final bytes require another syntax preflight.
pub(crate) fn format_planned_writes(
    plans: &mut [PlannedWrite],
    workspace_root: &Path,
    extra_roots: &[PathBuf],
    cancel: Option<&CancellationToken>,
) -> bool {
    // Each formatter owns a child and three pipe threads. Bound simultaneous
    // children and visit every plan even after the first changed file.
    const MAX_CONCURRENT_FORMATTERS: usize = 4;
    let chunk_size = plans.len().div_ceil(MAX_CONCURRENT_FORMATTERS).max(1);
    plans
        .par_chunks_mut(chunk_size)
        .map(|chunk| {
            let mut changed = false;
            for plan in chunk {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    break;
                }
                changed |= format_single_plan(plan, workspace_root, extra_roots, cancel);
            }
            changed
        })
        .reduce(|| false, |left, right| left || right)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_ws(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("agyrs-fmt-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir temp ws");
        dir
    }

    #[test]
    fn detect_rust_edition_direct_package_and_whitelist() {
        let root = temp_ws("direct");
        let sub = root.join("crates").join("pkg");
        std::fs::create_dir_all(sub.join("src")).expect("mkdir src");
        let target = sub.join("src/lib.rs");
        std::fs::write(&target, "pub fn f() {}\n").expect("write lib.rs");

        // Direct [package] edition with trailing comment, ignoring later sections.
        std::fs::write(
            sub.join("Cargo.toml"),
            "[package]\nname = \"pkg\"\nedition = \"2024\" # rust 2024\n\n[package.metadata]\nedition = \"2015\"\n",
        )
        .expect("write Cargo.toml");
        assert_eq!(detect_rust_edition(&target, &root).as_deref(), Some("2024"));

        // Single-quoted edition in whitelist is accepted.
        std::fs::write(
            sub.join("Cargo.toml"),
            "[package]\nname = \"pkg\"\nedition = '2021'\n",
        )
        .expect("write Cargo.toml");
        assert_eq!(detect_rust_edition(&target, &root).as_deref(), Some("2021"));

        // Non-whitelist values must never be forwarded to rustfmt CLI.
        for bad in ["2099", "future", "2024 --check", ""] {
            std::fs::write(
                sub.join("Cargo.toml"),
                format!("[package]\nname = \"pkg\"\nedition = \"{bad}\"\n"),
            )
            .expect("write invalid edition");
            assert_eq!(detect_rust_edition(&target, &root), None, "bad={bad}");
        }

        // Unquoted or missing edition does not fabricate an edition.
        std::fs::write(
            sub.join("Cargo.toml"),
            "[package]\nname = \"pkg\"\nedition = 2024\n",
        )
        .expect("write unquoted");
        assert_eq!(detect_rust_edition(&target, &root), None);

        // Must stop at workspace_root boundary and not leak into parent directory Cargo.toml.
        let inner_ws = root.join("inner");
        std::fs::create_dir_all(inner_ws.join("src")).expect("mkdir inner/src");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"outer\"\nedition = \"2018\"\n",
        )
        .expect("write outer");
        assert_eq!(
            detect_rust_edition(&inner_ws.join("src/main.rs"), &inner_ws),
            None
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_rust_edition_inherits_workspace_and_same_file_workspace_package() {
        let root = temp_ws("inherit");
        let member = root.join("crates").join("child");
        std::fs::create_dir_all(member.join("src")).expect("mkdir member/src");
        let target = member.join("src/lib.rs");
        std::fs::write(&target, "pub fn c() {}\n").expect("write lib.rs");

        // 1. Ancestor [workspace.package] inheritance via `edition.workspace = true`.
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/child\"]\n\n[workspace.package]\nedition = \"2024\"\n",
        )
        .expect("write ws Cargo.toml");
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"child\"\nedition.workspace = true\n",
        )
        .expect("write member Cargo.toml");
        assert_eq!(detect_rust_edition(&target, &root).as_deref(), Some("2024"));

        // 2. Inline table `edition = { workspace = true }` also inherits from ancestor.
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"child\"\nedition = { workspace = true }\n",
        )
        .expect("write inline workspace inherit");
        assert_eq!(detect_rust_edition(&target, &root).as_deref(), Some("2024"));

        // 3. Inline table `edition = { workspace = false }` must NOT inherit.
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"child\"\nedition = { workspace = false }\n",
        )
        .expect("write false workspace inherit");
        assert_eq!(detect_rust_edition(&target, &root), None);

        // 4. Same-file [package] + [workspace.package] overrides ancestor.
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"child\"\nedition.workspace = true\n\n[workspace.package]\nedition = \"2021\"\n",
        )
        .expect("write same-file workspace.package");
        assert_eq!(detect_rust_edition(&target, &root).as_deref(), Some("2021"));

        // 5. Same-file invalid workspace edition stops without leaking to ancestor.
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"child\"\nedition.workspace = true\n\n[workspace.package]\nedition = \"2099\"\n",
        )
        .expect("write invalid same-file workspace.package");
        assert_eq!(detect_rust_edition(&target, &root), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_rust_edition_respects_rustfmt_toml_override() {
        let root = temp_ws("rustfmt-cfg");
        let sub = root.join("sub");
        std::fs::create_dir_all(sub.join("src")).expect("mkdir sub/src");
        let target = sub.join("src/lib.rs");
        std::fs::write(&target, "fn x() {}\n").expect("write lib.rs");
        std::fs::write(
            sub.join("Cargo.toml"),
            "[package]\nname = \"sub\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo.toml");

        // Commented-out edition or unrelated options in rustfmt.toml must not suppress detection.
        let rf_path = root.join("rustfmt.toml");
        std::fs::write(&rf_path, "max_width = 100\n# edition = \"2018\"\n")
            .expect("write rustfmt.toml");
        assert_eq!(detect_rust_edition(&target, &root).as_deref(), Some("2024"));

        // Non-comment edition in rustfmt.toml suppresses Cargo.toml detection.
        std::fs::write(&rf_path, "max_width = 100\nedition = \"2018\" # override\n")
            .expect("write rustfmt.toml override");
        assert_eq!(detect_rust_edition(&target, &root), None);
        let _ = std::fs::remove_file(&rf_path);

        // Subcrate rustfmt.toml setting edition takes priority and suppresses Cargo.toml detection.
        let sub_rf_path = sub.join("rustfmt.toml");
        std::fs::write(&sub_rf_path, "edition = \"2021\"\n").expect("write sub rustfmt.toml");
        assert_eq!(detect_rust_edition(&target, &root), None);

        // Subcrate rustfmt.toml without edition shadows root .rustfmt.toml edition.
        std::fs::write(&sub_rf_path, "max_width = 80\n")
            .expect("write sub rustfmt.toml without edition");
        let dot_rf_path = root.join(".rustfmt.toml");
        std::fs::write(&dot_rf_path, "edition = \"2021\"\n").expect("write .rustfmt.toml");
        assert_eq!(detect_rust_edition(&target, &root).as_deref(), Some("2024"));

        // Hidden .rustfmt.toml in workspace_root suppresses detection when subcrate has no config.
        let _ = std::fs::remove_file(&sub_rf_path);
        assert_eq!(detect_rust_edition(&target, &root), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn format_planned_writes_resolves_sibling_extra_root_for_edition_and_local_bin() {
        let base = temp_ws("sibling-fmt");
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        std::fs::create_dir_all(&repo_a).expect("mkdir repo-a");
        std::fs::create_dir_all(repo_b.join("src")).expect("mkdir repo-b/src");
        std::fs::write(
            repo_b.join("Cargo.toml"),
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write repo-b Cargo.toml");
        let rs_b = repo_b.join("src/lib.rs");
        std::fs::write(&rs_b, "pub fn b() {}\n").expect("write lib.rs");

        assert_eq!(
            effective_format_root(&rs_b, &repo_a, std::slice::from_ref(&repo_b)),
            repo_b.as_path()
        );
        assert_eq!(
            detect_rust_edition(
                &rs_b,
                effective_format_root(&rs_b, &repo_a, std::slice::from_ref(&repo_b))
            )
            .as_deref(),
            Some("2024")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn js_formatter_prefers_biome_exe_and_aggregates_missing_fallbacks() {
        let root = temp_ws("biome-exe");
        let bin = root.join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin).expect("mkdir .bin");
        let ts_file = root.join("app.ts");
        std::fs::write(&ts_file, "export const x = 1;\n").expect("write app.ts");

        // No local tools -> global chain biome.exe -> biome.cmd -> prettier.cmd.
        let global_spec = select_formatter(&ts_file, &root).expect("global ts formatter");
        assert_eq!(global_spec.program, OsString::from("biome.exe"));
        assert_eq!(global_spec.fallbacks.len(), 2);
        assert_eq!(global_spec.fallbacks[0].0, OsString::from("biome.cmd"));
        assert_eq!(global_spec.fallbacks[1].0, OsString::from("prettier.cmd"));

        // Local prettier.cmd < local biome.cmd < local biome.exe.
        let prettier_cmd = bin.join("prettier.cmd");
        std::fs::write(&prettier_cmd, "@echo off\r\n").expect("write prettier.cmd");
        let s1 = select_formatter(&ts_file, &root).expect("local prettier");
        assert_eq!(s1.label, "prettier");
        assert!(s1.fallbacks.is_empty());

        let biome_cmd = bin.join("biome.cmd");
        std::fs::write(&biome_cmd, "@echo off\r\n").expect("write biome.cmd");
        let s2 = select_formatter(&ts_file, &root).expect("local biome.cmd");
        assert_eq!(s2.program, clean_cli_path(&biome_cmd).into_os_string());

        let biome_exe = bin.join("biome.exe");
        std::fs::write(&biome_exe, b"").expect("write biome.exe");
        let s3 = select_formatter(&ts_file, &root).expect("local biome.exe");
        assert_eq!(s3.program, clean_cli_path(&biome_exe).into_os_string());

        // Multi-fallback execution: missing primaries fall through to working cmd and aggregate missing labels if all fail.
        let all_missing = FormatterCommand {
            label: "biome",
            program: OsString::from("agyrs-missing-biome-1.exe"),
            args: Vec::new(),
            fallbacks: vec![
                (
                    OsString::from("agyrs-missing-biome-2.cmd"),
                    Vec::new(),
                    "biome",
                ),
                (
                    OsString::from("agyrs-missing-prettier.cmd"),
                    Vec::new(),
                    "prettier",
                ),
            ],
            fallback_on_nonzero_exit: false,
        };
        let (res, _) = execute_formatter(&all_missing, &root, "export const x = 1;\n", None);
        match res {
            RunFormatterResult::Skipped(msg) => {
                assert_eq!(msg, "biome / prettier not found");
            }
            RunFormatterResult::Formatted(_) => panic!("expected skipped"),
        }

        // Missing primary + first fallback falls through to second fallback.
        let hit_last = FormatterCommand {
            label: "biome",
            program: OsString::from("agyrs-missing-biome-1.exe"),
            args: Vec::new(),
            fallbacks: vec![
                (
                    OsString::from("agyrs-missing-biome-2.cmd"),
                    Vec::new(),
                    "biome",
                ),
                (
                    clean_cli_path(&biome_cmd).into_os_string(),
                    Vec::new(),
                    "biome",
                ),
            ],
            fallback_on_nonzero_exit: false,
        };
        std::fs::write(&biome_cmd, "@echo off\r\necho formatted_ok\r\n").expect("write mock cmd");
        let (res2, label2) = execute_formatter(&hit_last, &root, "input\n", None);
        assert_eq!(label2, "biome");
        match res2 {
            RunFormatterResult::Formatted(bytes) => {
                assert!(String::from_utf8_lossy(&bytes).contains("formatted_ok"));
            }
            RunFormatterResult::Skipped(msg) => panic!("expected formatted, got skipped: {msg}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_formatter_follows_nearest_project_config_and_biome_wins_ties() {
        let root = temp_ws("formatter-priority");
        let bin = root.join("node_modules/.bin");
        let app = root.join("apps/web");
        let nested = app.join("src/nested");
        std::fs::create_dir_all(&bin).expect("mkdir bin");
        std::fs::create_dir_all(&nested).expect("mkdir nested");
        let target = nested.join("view.mts");
        std::fs::write(&target, "export const x=1;\n").expect("seed source");
        std::fs::write(bin.join("biome.exe"), b"").expect("mock biome");
        std::fs::write(bin.join("prettier.cmd"), "@echo off\r\n").expect("mock prettier");

        let default = select_formatter(&target, &root).expect("default formatter");
        assert_eq!(default.label, "biome");
        assert_eq!(
            Path::new(&default.program),
            clean_cli_path(&bin.join("biome.exe"))
        );

        std::fs::write(app.join(".prettierrc.json"), "{}").expect("prettier config");
        let prettier = select_formatter(&target, &root).expect("prettier formatter");
        assert_eq!(prettier.label, "prettier");
        assert_eq!(
            Path::new(&prettier.program),
            clean_cli_path(&bin.join("prettier.cmd"))
        );

        std::fs::write(nested.join("biome.jsonc"), "{}").expect("nearest biome config");
        let nested_biome = select_formatter(&target, &root).expect("nested biome formatter");
        assert_eq!(nested_biome.label, "biome");

        std::fs::remove_file(nested.join("biome.jsonc")).expect("remove nested config");
        std::fs::write(app.join("biome.json"), "{}").expect("same-level biome config");
        let tied = select_formatter(&target, &root).expect("tied formatter");
        assert_eq!(tied.label, "biome");

        std::fs::remove_file(app.join("biome.json")).expect("remove app biome");
        std::fs::remove_file(app.join(".prettierrc.json")).expect("remove app prettier");
        std::fs::write(app.join("package.json"), r#"{"prettier":{}}"#).expect("package config");
        let package_prettier = select_formatter(&target, &root).expect("package formatter");
        assert_eq!(package_prettier.label, "prettier");
        let jsonc = select_formatter(&app.join("settings.jsonc"), &root).expect("jsonc formatter");
        assert_eq!(jsonc.label, "prettier");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn configured_biome_tries_path_before_local_prettier() {
        let root = temp_ws("biome-path-priority");
        let bin = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin).unwrap();
        let prettier = bin.join("prettier.cmd");
        std::fs::write(&prettier, "@echo off\r\n").unwrap();
        std::fs::write(root.join("biome.json"), "{}").unwrap();

        let spec = select_formatter(&root.join("app.ts"), &root).unwrap();
        assert_eq!(spec.label, "biome");
        assert_eq!(spec.program, OsString::from("biome.exe"));
        assert_eq!(spec.fallbacks[0].0, OsString::from("biome.cmd"));
        assert_eq!(Path::new(&spec.fallbacks[1].0), clean_cli_path(&prettier));
        assert!(!spec.fallback_on_nonzero_exit);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn js_formatter_searches_deep_ancestors_only_within_workspace() {
        let parent = temp_ws("deep-formatter-config");
        let root = parent.join("project");
        let bin = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("biome.exe"), b"").unwrap();
        std::fs::write(bin.join("prettier.cmd"), "@echo off\r\n").unwrap();
        std::fs::write(parent.join(".prettierrc"), "{}").unwrap();
        let nested = root.join("d/".repeat(17));
        std::fs::create_dir_all(&nested).unwrap();
        let target = nested.join("app.ts");

        assert_eq!(select_formatter(&target, &root).unwrap().label, "biome");
        std::fs::write(root.join(".prettierrc"), "{}").unwrap();
        assert_eq!(select_formatter(&target, &root).unwrap().label, "prettier");
        let _ = std::fs::remove_dir_all(parent);
    }

    #[test]
    fn formats_rust_2024_let_chains_when_rustfmt_is_available() {
        let probe = Command::new("rustfmt")
            .arg("--version")
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if !probe.as_ref().is_ok_and(|out| out.status.success()) {
            let required = ["CI", "AGYRS_REQUIRE_ENV_TESTS"]
                .into_iter()
                .any(agyrs_core::env_flags::env_var_is_truthy);
            assert!(
                !required,
                "rustfmt required for Rust 2024 formatter test: {probe:?}"
            );
            eprintln!("[SKIP] rustfmt unavailable: {probe:?}");
            return;
        }

        let root = temp_ws("rust2024");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo2024\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo.toml");

        let rs_file = root.join("src/lib.rs");
        let raw_code = "pub fn pair(a: Option<i32>, b: Option<i32>) -> i32 { if let Some(x) = a && let Some(y) = b { x + y } else { 0 } }\n";
        std::fs::write(&rs_file, raw_code).expect("write lib.rs");

        let mut plan = PlannedWrite::new_write(rs_file, "src/lib.rs".to_string(), false);
        plan.source = crate::types::DiskSnapshot::regular(raw_code.as_bytes().to_vec(), None);
        plan.new_bytes = raw_code.as_bytes().to_vec();
        plan.diff_old_text = Some(raw_code.to_string());

        format_planned_writes(std::slice::from_mut(&mut plan), &root, &[], None);
        assert!(
            plan.match_notes.iter().any(|n| n == "formatted: rustfmt"),
            "expected rustfmt success with --edition 2024, got notes: {:?}",
            plan.match_notes
        );
        let formatted = plan.diff_new_text.as_deref().expect("diff_new_text");
        assert!(formatted.contains("&& let Some(y) = b"), "{formatted}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn formatter_timeout_and_escaped_handle_drain_are_bounded() {
        // 1. Direct bounded drain returns None promptly when a reader channel stays open.
        let (_held_tx, open_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let started = Instant::now();
        let drained = recv_bounded(Some(open_rx), Instant::now() + Duration::from_millis(60));
        assert!(drained.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "bounded drain exceeded cap: {:?}",
            started.elapsed()
        );

        let root = temp_ws("timeout-drain");
        let safe_cwd = clean_cli_path(&std::env::temp_dir());

        // 2. Stalled formatter exceeds timeout, kills tree, and returns Skipped promptly.
        let slow_cmd = root.join("slow.cmd");
        std::fs::write(&slow_cmd, "@echo off\r\nping -n 20 127.0.0.1 >nul\r\n")
            .expect("write slow.cmd");
        let slow_start = Instant::now();
        let slow_res = run_single_command_with_options(
            &clean_cli_path(&slow_cmd).into_os_string(),
            &[],
            "mock-slow",
            &safe_cwd,
            "input\n",
            RunCommandOptions {
                timeout: Duration::from_millis(150),
                drain_timeout: Duration::from_millis(150),
                cancel: None,
            },
        )
        .expect("spawn slow.cmd");
        assert!(
            slow_start.elapsed() < Duration::from_secs(5),
            "timeout kill stalled: {:?}",
            slow_start.elapsed()
        );
        match slow_res {
            SingleCommandOutcome::Skipped(msg) => {
                assert!(msg.contains("timed out"), "unexpected message: {msg}");
            }
            SingleCommandOutcome::Formatted(_) | SingleCommandOutcome::NonZeroExit(_) => {
                panic!("expected timeout skip");
            }
        }

        // 3. Detached grandchild inheriting stdout pipe does not block past drain_timeout.
        let escaped_cmd = root.join("escaped.cmd");
        std::fs::write(
            &escaped_cmd,
            "@echo off\r\nstart /b ping -n 3 127.0.0.1\r\nexit /b 0\r\n",
        )
        .expect("write escaped.cmd");
        let esc_start = Instant::now();
        let esc_res = run_single_command_with_options(
            &clean_cli_path(&escaped_cmd).into_os_string(),
            &[],
            "mock-escaped",
            &safe_cwd,
            "input\n",
            RunCommandOptions {
                timeout: Duration::from_secs(2),
                drain_timeout: Duration::from_millis(150),
                cancel: None,
            },
        )
        .expect("spawn escaped.cmd");
        let esc_elapsed = esc_start.elapsed();
        assert!(
            esc_elapsed < Duration::from_millis(1_200),
            "escaped grandchild pipe stalled formatter drain: {esc_elapsed:?}"
        );
        match esc_res {
            SingleCommandOutcome::Skipped(msg) => {
                assert!(
                    msg.contains("stdout drain timed out"),
                    "expected stdout drain timeout skip, got: {msg}"
                );
            }
            SingleCommandOutcome::Formatted(_) | SingleCommandOutcome::NonZeroExit(_) => {
                panic!("expected stdout drain timeout skip for escaped grandchild");
            }
        }

        // Wait for the short-lived `ping -n 3` grandchild (~2s) to exit so nextest sees no leaked pipe handle.
        std::thread::sleep(Duration::from_millis(2_500).saturating_sub(esc_start.elapsed()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_rust_edition_handles_quoted_headers_table_arrays_and_first_write_guard() {
        let root = temp_ws("quoted-headers");
        let sub = root.join("crates").join("pkg");
        std::fs::create_dir_all(sub.join("src")).expect("mkdir src");
        let target = sub.join("src/lib.rs");
        std::fs::write(&target, "pub fn f() {}\n").expect("write lib.rs");

        // Quoted table headers & table arrays after [package] must switch to Other and never overwrite edition.
        std::fs::write(
            sub.join("Cargo.toml"),
            concat!(
                "[package]\n",
                "name = \"pkg\"\n",
                "edition = \"2024\"\n\n",
                "[package.metadata.\"docs.rs\"]\n",
                "edition = \"2018\"\n\n",
                "[target.'cfg(windows)'.dependencies]\n",
                "edition = \"2018\"\n\n",
                "[[bin]]\n",
                "name = \"tool\"\n",
                "edition = \"2018\"\n",
            ),
        )
        .expect("write Cargo.toml with quoted headers");
        assert_eq!(detect_rust_edition(&target, &root).as_deref(), Some("2024"));

        // When [package] omits edition, quoted sub-headers must still switch out of [package].
        std::fs::write(
            sub.join("Cargo.toml"),
            concat!(
                "[package]\n",
                "name = \"pkg\"\n\n",
                "[package.metadata.\"docs.rs\"]\n",
                "edition = \"2018\"\n\n",
                "[target.'cfg(windows)'.dependencies]\n",
                "edition = \"2021\"\n",
            ),
        )
        .expect("write Cargo.toml without package edition");
        assert_eq!(detect_rust_edition(&target, &root), None);

        // First-write guard keeps initial [package] edition even if a duplicate key appears later.
        std::fs::write(
            sub.join("Cargo.toml"),
            "[package]\nname = \"pkg\"\nedition = \"2024\"\nedition = \"2018\"\n",
        )
        .expect("write duplicate edition");
        assert_eq!(detect_rust_edition(&target, &root).as_deref(), Some("2024"));

        // Quoted headers after [workspace.package] also switch to Other and keep workspace edition intact.
        std::fs::write(
            root.join("Cargo.toml"),
            concat!(
                "[workspace]\n",
                "members = [\"crates/pkg\"]\n\n",
                "[workspace.package]\n",
                "edition = \"2024\"\n\n",
                "[workspace.metadata.\"docs.rs\"]\n",
                "edition = \"2018\"\n\n",
                "[target.'cfg(windows)'.dependencies]\n",
                "edition = \"2018\"\n",
            ),
        )
        .expect("write root workspace Cargo.toml");
        std::fs::write(
            sub.join("Cargo.toml"),
            "[package]\nname = \"pkg\"\nedition.workspace = true\n",
        )
        .expect("write member Cargo.toml");
        assert_eq!(detect_rust_edition(&target, &root).as_deref(), Some("2024"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn select_formatter_prefers_nearest_subcrate_rustfmt_config() {
        let root = temp_ws("subcrate-rustfmt");
        let sub = root.join("crates").join("sub");
        std::fs::create_dir_all(sub.join("src")).expect("mkdir crates/sub/src");
        let target = sub.join("src/lib.rs");
        std::fs::write(&target, "pub fn f() {}\n").expect("write lib.rs");
        std::fs::write(
            sub.join("Cargo.toml"),
            "[package]\nname = \"sub\"\nedition = \"2024\"\n",
        )
        .expect("write sub Cargo.toml");

        let root_rf = root.join("rustfmt.toml");
        std::fs::write(&root_rf, "max_width = 100\nedition = \"2018\"\n")
            .expect("write root rustfmt.toml");
        let sub_rf = sub.join("rustfmt.toml");
        std::fs::write(&sub_rf, "max_width = 60\n").expect("write sub rustfmt.toml");

        let expected_sub_rf = clean_cli_path(&canonicalize_best_effort(&sub_rf)).into_os_string();
        let expected_root_rf = clean_cli_path(&canonicalize_best_effort(&root_rf)).into_os_string();

        // 1. Both subcrate and root rustfmt.toml exist -> subcrate wins, and Cargo.toml edition is passed because subcrate config omits edition.
        let spec = select_formatter(&target, &root).expect("rs formatter");
        assert_eq!(spec.program, OsString::from("rustfmt"));
        assert!(
            spec.args
                .windows(2)
                .any(|w| w[0] == "--config-path" && w[1] == expected_sub_rf),
            "expected subcrate rustfmt.toml in args: {:?}",
            spec.args
        );
        assert!(
            !spec.args.contains(&expected_root_rf),
            "root rustfmt.toml must not be passed when subcrate config exists: {:?}",
            spec.args
        );
        assert!(
            spec.args
                .windows(2)
                .any(|w| w[0] == "--edition" && w[1] == "2024"),
            "expected --edition 2024 when subcrate rustfmt.toml omits edition: {:?}",
            spec.args
        );

        // 2. Subcrate .rustfmt.toml also beats root rustfmt.toml.
        let _ = std::fs::remove_file(&sub_rf);
        let sub_dot_rf = sub.join(".rustfmt.toml");
        std::fs::write(&sub_dot_rf, "edition = \"2021\"\n").expect("write sub .rustfmt.toml");
        let expected_sub_dot_rf =
            clean_cli_path(&canonicalize_best_effort(&sub_dot_rf)).into_os_string();
        let spec_dot = select_formatter(&target, &root).expect("rs formatter (.rustfmt.toml)");
        assert!(
            spec_dot
                .args
                .windows(2)
                .any(|w| w[0] == "--config-path" && w[1] == expected_sub_dot_rf),
            "expected subcrate .rustfmt.toml in args: {:?}",
            spec_dot.args
        );
        assert!(
            !spec_dot.args.contains(&OsString::from("--edition")),
            "expected --edition suppressed when subcrate .rustfmt.toml sets edition: {:?}",
            spec_dot.args
        );

        // 3. Removing subcrate config falls back to root rustfmt.toml.
        let _ = std::fs::remove_file(&sub_dot_rf);
        let spec_root = select_formatter(&target, &root).expect("rs formatter (root fallback)");
        assert!(
            spec_root
                .args
                .windows(2)
                .any(|w| w[0] == "--config-path" && w[1] == expected_root_rf),
            "expected root rustfmt.toml fallback in args: {:?}",
            spec_root.args
        );
        assert!(
            !spec_root.args.contains(&OsString::from("--edition")),
            "expected --edition suppressed by root rustfmt.toml: {:?}",
            spec_root.args
        );

        // 4. Must not leak above workspace_root boundary.
        let spec_bounded = select_formatter(&target, &sub).expect("rs formatter (sub as root)");
        assert!(
            !spec_bounded.args.contains(&OsString::from("--config-path")),
            "must not read rustfmt.toml above workspace_root: {:?}",
            spec_bounded.args
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn markdown_biome_nonzero_exit_falls_back_to_prettier_but_not_on_timeout_or_cancel() {
        let root = temp_ws("md-biome-fallback");
        let bin = root.join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin).expect("mkdir .bin");

        let biome_cmd = bin.join("biome.cmd");
        let prettier_cmd = bin.join("prettier.cmd");
        let prettier_flag = bin.join("prettier.ran");

        std::fs::write(
            &biome_cmd,
            "@echo off\r\necho unsupported markdown 1>&2\r\nexit /b 1\r\n",
        )
        .expect("write failing biome.cmd");
        std::fs::write(
            &prettier_cmd,
            "@echo off\r\necho ran > \"%~dp0prettier.ran\"\r\necho # Formatted by prettier\r\n",
        )
        .expect("write mock prettier.cmd");

        let md_file = root.join("README.md");
        let mdx_file = root.join("guide.mdx");
        let ts_file = root.join("app.ts");
        std::fs::write(&md_file, "# raw\n").expect("write README.md");
        std::fs::write(&mdx_file, "# raw mdx\n").expect("write guide.mdx");
        std::fs::write(&ts_file, "export const x = 1;\n").expect("write app.ts");

        // 1. select_formatter enables nonzero-exit fallback + prettier fallbacks for .md/.mdx, not .ts.
        let md_spec = select_formatter(&md_file, &root).expect("md formatter");
        assert_eq!(md_spec.label, "biome");
        assert!(md_spec.fallback_on_nonzero_exit);
        assert_eq!(md_spec.fallbacks.len(), 2);
        assert_eq!(
            md_spec.fallbacks[0].0,
            clean_cli_path(&prettier_cmd).into_os_string()
        );
        assert_eq!(md_spec.fallbacks[1].0, OsString::from("prettier.cmd"));

        let mdx_spec = select_formatter(&mdx_file, &root).expect("mdx formatter");
        assert_eq!(mdx_spec.label, "biome");
        assert!(mdx_spec.fallback_on_nonzero_exit);

        let ts_spec = select_formatter(&ts_file, &root).expect("ts formatter");
        assert_eq!(ts_spec.label, "biome");
        assert!(!ts_spec.fallback_on_nonzero_exit);
        assert!(ts_spec.fallbacks.is_empty());

        // 2. Non-zero biome exit on .md falls back to prettier and formats successfully.
        let mut plan = PlannedWrite::new_write(md_file, "README.md".to_string(), false);
        plan.source = crate::types::DiskSnapshot::regular(b"# raw\n".to_vec(), None);
        plan.new_bytes = b"# raw\n".to_vec();
        plan.diff_old_text = Some("# raw\n".to_string());
        format_planned_writes(std::slice::from_mut(&mut plan), &root, &[], None);
        assert!(
            plan.match_notes.iter().any(|n| n == "formatted: prettier"),
            "expected prettier fallback formatting note, got: {:?}",
            plan.match_notes
        );
        assert!(
            plan.diff_new_text
                .as_deref()
                .is_some_and(|text| text.contains("# Formatted by prettier")),
            "unexpected formatted text: {:?}",
            plan.diff_new_text
        );
        assert!(prettier_flag.exists(), "mock prettier should have run");

        // 3. Global-style chain: missing biome.exe -> non-zero biome.cmd -> succeeding prettier.cmd.
        let _ = std::fs::remove_file(&prettier_flag);
        let global_like = FormatterCommand {
            label: "biome",
            program: OsString::from("agyrs-missing-biome-for-md.exe"),
            args: Vec::new(),
            fallbacks: vec![
                (
                    clean_cli_path(&biome_cmd).into_os_string(),
                    Vec::new(),
                    "biome",
                ),
                (
                    clean_cli_path(&prettier_cmd).into_os_string(),
                    Vec::new(),
                    "prettier",
                ),
            ],
            fallback_on_nonzero_exit: true,
        };
        let (global_res, global_label) = execute_formatter(&global_like, &root, "# raw\n", None);
        assert_eq!(global_label, "prettier");
        match global_res {
            RunFormatterResult::Formatted(bytes) => {
                assert!(String::from_utf8_lossy(&bytes).contains("# Formatted by prettier"));
            }
            RunFormatterResult::Skipped(msg) => panic!("expected prettier fallback, got: {msg}"),
        }

        // 4. Timeout in primary biome must NOT fall back to prettier.
        std::fs::write(&biome_cmd, "@echo off\r\nping -n 20 127.0.0.1 >nul\r\n")
            .expect("write slow biome.cmd");
        let _ = std::fs::remove_file(&prettier_flag);
        let (timeout_res, timeout_label) = execute_formatter_with_options(
            &md_spec,
            &root,
            "# slow\n",
            RunCommandOptions {
                timeout: Duration::from_millis(150),
                drain_timeout: Duration::from_millis(150),
                cancel: None,
            },
        );
        assert_eq!(timeout_label, "biome");
        match timeout_res {
            RunFormatterResult::Skipped(msg) => {
                assert!(msg.contains("timed out"), "unexpected timeout msg: {msg}");
            }
            RunFormatterResult::Formatted(_) => panic!("expected timeout skip without fallback"),
        }
        assert!(
            !prettier_flag.exists(),
            "prettier fallback must not run after biome timeout"
        );

        // 5. Cancellation (pre-cancelled and in-flight) must NOT fall back to prettier.
        let pre_cancel = CancellationToken::new();
        pre_cancel.cancel();
        let (pre_res, pre_label) = execute_formatter(&md_spec, &root, "# raw\n", Some(&pre_cancel));
        assert_eq!(pre_label, "biome");
        match pre_res {
            RunFormatterResult::Skipped(msg) => {
                assert!(msg.contains("cancelled"), "unexpected cancel msg: {msg}");
            }
            RunFormatterResult::Formatted(_) => panic!("expected cancel skip without fallback"),
        }
        assert!(
            !prettier_flag.exists(),
            "prettier fallback must not run when pre-cancelled"
        );

        let live_cancel = CancellationToken::new();
        let trigger_cancel = live_cancel.clone();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            trigger_cancel.cancel();
        });
        let (live_res, live_label) = execute_formatter_with_options(
            &md_spec,
            &root,
            "# raw\n",
            RunCommandOptions {
                timeout: Duration::from_secs(5),
                drain_timeout: Duration::from_millis(150),
                cancel: Some(&live_cancel),
            },
        );
        cancel_thread.join().expect("join cancel thread");
        assert_eq!(live_label, "biome");
        match live_res {
            RunFormatterResult::Skipped(msg) => {
                assert!(msg.contains("cancelled"), "unexpected cancel msg: {msg}");
            }
            RunFormatterResult::Formatted(_) => panic!("expected live cancel skip"),
        }
        assert!(
            !prettier_flag.exists(),
            "prettier fallback must not run after in-flight cancellation"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

//! Pre-commit external formatter runner (stdin -> stdout) with 10s watchdog and encoding/EOL preservation.

use crate::types::{MAX_EDIT_FILE_BYTES, PlanKind, PlannedWrite};
use agyrs_core::encoding::{
    DetectedEncoding, RequestedEncoding, decode_text_buffer_with_gb_fallback,
    encode_text_buffer_strict,
};
use agyrs_core::paths::strip_windows_verbatim;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const FORMATTER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FORMATTER_STDERR_BYTES: u64 = 8 * 1024;

struct FormatterCommand {
    label: &'static str,
    program: OsString,
    args: Vec<OsString>,
    fallback_on_not_found: Option<(OsString, Vec<OsString>, &'static str)>,
}

enum RunFormatterResult {
    Formatted(Vec<u8>),
    Skipped(String),
}

fn clean_cli_path(path: &Path) -> PathBuf {
    strip_windows_verbatim(path.to_path_buf())
}

fn select_formatter(target_path: &Path, workspace_root: &Path) -> Option<FormatterCommand> {
    let ext = target_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;
    let abs_clean = clean_cli_path(target_path);
    match ext.as_str() {
        "rs" => Some(FormatterCommand {
            label: "rustfmt",
            program: OsString::from("rustfmt"),
            args: vec![OsString::from("--emit"), OsString::from("stdout")],
            fallback_on_not_found: None,
        }),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "json" | "css" | "md" => {
            let local_bin = workspace_root.join("node_modules").join(".bin");
            let local_biome = clean_cli_path(&local_bin.join("biome.cmd"));
            let local_prettier = clean_cli_path(&local_bin.join("prettier.cmd"));
            let biome_args = vec![
                OsString::from("format"),
                OsString::from("--stdin-file-path"),
                abs_clean.as_os_str().to_os_string(),
            ];
            let prettier_args = vec![
                OsString::from("--stdin-filepath"),
                abs_clean.as_os_str().to_os_string(),
            ];
            if local_biome.is_file() {
                Some(FormatterCommand {
                    label: "biome",
                    program: local_biome.into_os_string(),
                    args: biome_args,
                    fallback_on_not_found: None,
                })
            } else if local_prettier.is_file() {
                Some(FormatterCommand {
                    label: "prettier",
                    program: local_prettier.into_os_string(),
                    args: prettier_args,
                    fallback_on_not_found: None,
                })
            } else {
                Some(FormatterCommand {
                    label: "biome",
                    program: OsString::from("biome.cmd"),
                    args: biome_args,
                    fallback_on_not_found: Some((
                        OsString::from("prettier.cmd"),
                        prettier_args,
                        "prettier",
                    )),
                })
            }
        }
        "py" => Some(FormatterCommand {
            label: "ruff",
            program: OsString::from("ruff"),
            args: vec![
                OsString::from("format"),
                OsString::from("--stdin-filename"),
                abs_clean.into_os_string(),
                OsString::from("-"),
            ],
            fallback_on_not_found: None,
        }),
        "go" => Some(FormatterCommand {
            label: "gofmt",
            program: OsString::from("gofmt"),
            args: Vec::new(),
            fallback_on_not_found: None,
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

fn wait_child_with_timeout(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    let mut backoff = Duration::from_millis(2);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let now = Instant::now();
        if now >= deadline {
            let pid = child.id();
            kill_process_tree_sync(pid);
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        let sleep_for = backoff.min(deadline.saturating_duration_since(now));
        std::thread::sleep(sleep_for);
        backoff = backoff.saturating_mul(2).min(Duration::from_millis(25));
    }
}

fn run_single_command(
    program: &OsString,
    args: &[OsString],
    label: &str,
    workspace_root: &Path,
    utf8_input: &str,
) -> Result<RunFormatterResult, io::Error> {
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
    let stdin_handle = stdin_pipe.map(|mut pipe| {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&stdin_bytes);
            let _ = pipe.flush();
        })
    });
    let stdout_handle = stdout_pipe.map(|pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.take(MAX_EDIT_FILE_BYTES + 1).read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = stderr_pipe.map(|pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.take(MAX_FORMATTER_STDERR_BYTES).read_to_end(&mut buf);
            buf
        })
    });

    let wait_res = wait_child_with_timeout(&mut child, FORMATTER_TIMEOUT);
    if let Some(handle) = stdin_handle {
        let _ = handle.join();
    }
    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    match wait_res {
        Ok(Some(status)) if status.success() => {
            if stdout.is_empty() {
                Ok(RunFormatterResult::Skipped(format!(
                    "{label} returned empty stdout"
                )))
            } else if stdout.len() as u64 > MAX_EDIT_FILE_BYTES {
                Ok(RunFormatterResult::Skipped(format!(
                    "{label} output exceeds size limit"
                )))
            } else {
                Ok(RunFormatterResult::Formatted(stdout))
            }
        }
        Ok(Some(status)) => {
            let code = status
                .code()
                .map_or_else(|| "signal".to_string(), |c| format!("exit {c}"));
            let detail = String::from_utf8_lossy(&stderr);
            let first_line = detail.lines().next().map(str::trim).unwrap_or("");
            if first_line.is_empty() {
                Ok(RunFormatterResult::Skipped(format!("{label} {code}")))
            } else {
                Ok(RunFormatterResult::Skipped(format!(
                    "{label} {code}: {first_line}"
                )))
            }
        }
        Ok(None) => Ok(RunFormatterResult::Skipped(format!(
            "{label} timed out after {}s",
            FORMATTER_TIMEOUT.as_secs()
        ))),
        Err(err) => Ok(RunFormatterResult::Skipped(format!(
            "{label} wait failed: {err}"
        ))),
    }
}

fn execute_formatter(
    spec: &FormatterCommand,
    workspace_root: &Path,
    utf8_input: &str,
) -> (RunFormatterResult, &'static str) {
    let clean_ws = clean_cli_path(workspace_root);
    match run_single_command(&spec.program, &spec.args, spec.label, &clean_ws, utf8_input) {
        Ok(res) => (res, spec.label),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some((ref fb_prog, ref fb_args, fb_label)) = spec.fallback_on_not_found {
                match run_single_command(fb_prog, fb_args, fb_label, &clean_ws, utf8_input) {
                    Ok(res) => (res, fb_label),
                    Err(fb_err) if fb_err.kind() == io::ErrorKind::NotFound => (
                        RunFormatterResult::Skipped(format!(
                            "{} / {fb_label} not found",
                            spec.label
                        )),
                        fb_label,
                    ),
                    Err(fb_err) => (
                        RunFormatterResult::Skipped(format!("{fb_label} failed: {fb_err}")),
                        fb_label,
                    ),
                }
            } else {
                (
                    RunFormatterResult::Skipped(format!("{} not found", spec.label)),
                    spec.label,
                )
            }
        }
        Err(err) => (
            RunFormatterResult::Skipped(format!("{} spawn failed: {err}", spec.label)),
            spec.label,
        ),
    }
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

fn format_single_plan(plan: &mut PlannedWrite, workspace_root: &Path) {
    if plan.kind == PlanKind::Delete || plan.is_no_op || plan.restore_link.is_some() {
        return;
    }
    if plan.kind == PlanKind::Rename
        && !plan.replace_symlink_entry
        && plan.original_symlink_target.is_some()
    {
        return;
    }
    if plan.kind == PlanKind::Rename && plan.hunk_count == 0 && !plan.created {
        return;
    }

    let target_path = plan
        .rename_target_path
        .as_deref()
        .unwrap_or(&plan.write_target_path);
    let Some(spec) = select_formatter(target_path, workspace_root) else {
        return;
    };

    let orig_decoded = plan.original_bytes.as_deref().and_then(|orig| {
        decode_text_buffer_with_gb_fallback(orig, &plan.rel_path, RequestedEncoding::Auto, true)
            .ok()
    });
    let hint = orig_decoded.as_ref().map_or(RequestedEncoding::Auto, |d| {
        requested_encoding_hint(d.encoding)
    });
    let Ok(new_decoded) =
        decode_text_buffer_with_gb_fallback(&plan.new_bytes, &plan.rel_path, hint, true)
    else {
        return;
    };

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
        new_decoded.raw_content.clone()
    };

    let (outcome, tool_label) = execute_formatter(&spec, workspace_root, &utf8_input);
    let stdout_bytes = match outcome {
        RunFormatterResult::Formatted(bytes) => bytes,
        RunFormatterResult::Skipped(reason) => {
            plan.match_notes.push(format!("format: skipped ({reason})"));
            return;
        }
    };

    let Ok(formatted_raw) = String::from_utf8(stdout_bytes) else {
        plan.match_notes.push(format!(
            "format: skipped ({tool_label} emitted non-UTF-8 output)"
        ));
        return;
    };
    let formatted_body = formatted_raw
        .strip_prefix('\u{FEFF}')
        .unwrap_or(&formatted_raw);
    let formatted_norm = if formatted_body.as_bytes().contains(&b'\r') {
        formatted_body.replace("\r\n", "\n")
    } else {
        formatted_body.to_string()
    };
    let formatted_with_eol = if target_eol == "\r\n" {
        formatted_norm.replace('\n', "\r\n")
    } else {
        formatted_norm.clone()
    };

    let encoded = match encode_text_buffer_strict(
        &formatted_with_eol,
        target_encoding,
        target_has_bom,
        &plan.rel_path,
    ) {
        Ok(bytes) => bytes,
        Err(err) => {
            plan.match_notes
                .push(format!("format: skipped (re-encode failed: {err})"));
            return;
        }
    };

    plan.new_bytes = encoded;
    let old_lines = plan
        .diff_old_text
        .as_deref()
        .map_or(0, count_lines_normalized) as isize;
    plan.line_delta = count_lines_normalized(&formatted_norm) as isize - old_lines;
    plan.diff_new_text = Some(formatted_norm);
    if plan.kind == PlanKind::Write
        && plan.existed
        && plan.original_bytes.as_deref() == Some(plan.new_bytes.as_slice())
    {
        plan.is_no_op = true;
    }
    plan.match_notes.push(format!("formatted: {tool_label}"));
}

/// Runs best-effort pre-commit formatting on planned non-delete text writes outside any file locks.
pub(crate) fn format_planned_writes(plans: &mut [PlannedWrite], workspace_root: &Path) {
    for plan in plans {
        format_single_plan(plan, workspace_root);
    }
}

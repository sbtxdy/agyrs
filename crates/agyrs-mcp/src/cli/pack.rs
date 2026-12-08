//! `agyrs pack` CLI subcommand adapter (`pack_context`) with CLI-only `--out` file write.

use super::help::subcommand_help_text;
use super::options::{
    CLI_MAX_BYTES_CEILING, CliOutcome, CommonCliFlags, parse_inline_bool_flag, parse_int_flag,
    reject_inline_flag_value, resolve_cli_cwd, split_flag, take_int_flag, take_value,
    try_forward_request, unknown_option_error,
};
use agyrs_analyze::{
    DEFAULT_PACK_FILES, MAX_PACK_FILES, MIN_PACK_FILES, PackCompressMode, PackRequest,
    parse_pack_compress_mode, parse_pack_from_json, run_pack_context_request,
};
use agyrs_core::paths::{
    canonicalize_best_effort, is_windows_drive_relative_path, is_windows_reserved_device_path,
    resolve_path,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const DEFAULT_PACK_OUT_BYTES: usize = 512 * 1024;
const MAX_DEP_HOP_FLAG: usize = 5;

struct PreparedPackCli {
    request: PackRequest,
    base_cwd: PathBuf,
    runtime_cfg: agyrs_core::ToolRuntimeConfig,
    no_ipc: bool,
    out_file: Option<PathBuf>,
}

enum PreparePackOutcome {
    Ready(Box<PreparedPackCli>),
    Immediate(CliOutcome),
}

fn is_git_internal_path(path: &Path) -> bool {
    path.to_string_lossy()
        .split(['\\', '/'])
        .any(|seg| seg.eq_ignore_ascii_case(".git"))
}

fn validate_and_resolve_out_file(raw: &str) -> Result<PathBuf, CliOutcome> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliOutcome::usage_err(
            "Error: --out path must not be empty.",
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(CliOutcome::usage_err(
            "Error: --out path contains control characters.",
        ));
    }
    if trimmed.ends_with('/') || trimmed.ends_with('\\') {
        return Err(CliOutcome::usage_err(format!(
            "Error: --out target looks like a directory path (trailing separator): {trimmed:?}"
        )));
    }
    if is_windows_drive_relative_path(trimmed) {
        return Err(CliOutcome::usage_err(format!(
            "Error: Windows drive-relative path is not allowed for --out: {trimmed:?}"
        )));
    }
    if is_windows_reserved_device_path(trimmed) {
        return Err(CliOutcome::usage_err(format!(
            "Error: Windows reserved device path is not allowed for --out: {trimmed:?}"
        )));
    }
    let proc_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let abs = resolve_path(trimmed, &proc_cwd);
    let canon = canonicalize_best_effort(&abs);
    if is_git_internal_path(&abs) || is_git_internal_path(&canon) {
        return Err(CliOutcome::usage_err(format!(
            "Error: refusing to write --out inside .git directory: {}",
            abs.display()
        )));
    }
    if std::fs::symlink_metadata(&abs).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(CliOutcome::usage_err(format!(
            "Error: refusing to overwrite symbolic link --out target: {}",
            abs.display()
        )));
    }
    if abs.is_dir() || canon.is_dir() {
        return Err(CliOutcome::usage_err(format!(
            "Error: --out target is an existing directory: {}",
            abs.display()
        )));
    }
    Ok(abs)
}

static PACK_TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

fn write_packed_output_atomic(path: &Path, content: &str) -> Result<usize, String> {
    let canon = canonicalize_best_effort(path);
    if is_git_internal_path(path) || is_git_internal_path(&canon) {
        return Err(format!(
            "refusing to write --out inside .git directory: {}",
            path.display()
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory '{}': {e}", parent.display()))?;
    }
    let lf = content.replace("\r\n", "\n");
    let byte_len = lf.len();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pack.md");
    let seq = PACK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
    std::fs::write(&tmp_path, lf.as_bytes()).map_err(|e| {
        format!(
            "failed to write temporary file '{}': {e}",
            tmp_path.display()
        )
    })?;
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to rename to '{}': {err}", path.display()));
    }
    Ok(byte_len)
}

async fn prepare_pack_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PreparePackOutcome, CliOutcome> {
    let mut paths: Vec<String> = Vec::new();
    let mut include: Vec<String> = Vec::new();
    let mut exclude: Vec<String> = Vec::new();
    let mut diff: Option<bool> = None;
    let mut base: Option<String> = None;
    let mut staged: Option<bool> = None;
    let mut from_deps: Option<usize> = None;
    let mut include_rdeps: Option<bool> = None;
    let mut compress: Option<PackCompressMode> = None;
    let mut line_numbers: Option<bool> = None;
    let mut exclude_tests: Option<bool> = None;
    let mut max_files: Option<usize> = None;
    let mut out_raw: Option<String> = None;
    let mut common = CommonCliFlags::new();
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        if after_double_dash {
            paths.push(args[i].clone());
            i += 1;
            continue;
        }
        if args[i] == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }

        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                return Ok(PreparePackOutcome::Immediate(CliOutcome::ok(
                    subcommand_help_text("pack").unwrap_or(""),
                )));
            }
            "-p" | "--path" => paths.push(take_value(args, &mut i, inline_val, flag)?),
            "--include" => include.push(take_value(args, &mut i, inline_val, flag)?),
            "--exclude" => exclude.push(take_value(args, &mut i, inline_val, flag)?),
            "--diff" => diff = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--base" => base = Some(take_value(args, &mut i, inline_val, flag)?),
            "--staged" => staged = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--from-deps" => {
                if let Some(val) = inline_val {
                    from_deps = Some(parse_int_flag(val, "--from-deps", 1, MAX_DEP_HOP_FLAG)?);
                } else if let Some(next) = args.get(i + 1)
                    && !next.is_empty()
                    && next.chars().all(|c| c.is_ascii_digit())
                {
                    i += 1;
                    from_deps = Some(parse_int_flag(
                        &args[i],
                        "--from-deps",
                        1,
                        MAX_DEP_HOP_FLAG,
                    )?);
                } else {
                    from_deps = Some(1);
                }
            }
            "--deps" => {
                reject_inline_flag_value(flag, inline_val)?;
                from_deps = Some(1);
            }
            "--include-rdeps" => include_rdeps = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--compress" => {
                let raw = take_value(args, &mut i, inline_val, flag)?;
                compress = Some(parse_pack_compress_mode(&raw).map_err(CliOutcome::usage_err)?);
            }
            "--line-numbers" => line_numbers = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--no-line-numbers" => {
                reject_inline_flag_value(flag, inline_val)?;
                line_numbers = Some(false);
            }
            "--exclude-tests" => exclude_tests = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--max-files" => {
                max_files = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-files",
                    MIN_PACK_FILES,
                    MAX_PACK_FILES,
                )?);
            }
            "-o" | "--out" => out_raw = Some(take_value(args, &mut i, inline_val, flag)?),
            _ if common.try_parse_flag(flag, inline_val, args, &mut i, true, true)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("pack", other));
            }
            pos => paths.push(pos.to_string()),
        }
        i += 1;
    }

    let out_file = match out_raw.as_deref() {
        Some(raw) => Some(validate_and_resolve_out_file(raw)?),
        None => None,
    };

    let wants_json = common.json_file.is_some() || common.json_stdin;
    let (mut request, json_cwd) = if wants_json {
        if !paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional paths with --json-file / --json-stdin.",
            ));
        }
        let (payload, json_cwd) = common
            .load_json_object(
                stdin_override,
                "pack",
                None,
                None,
                "Error: `pack` JSON input must be an object.",
            )
            .await?;
        common.raise_default_max_bytes_for_json_max_chars(&payload);
        let req = match parse_pack_from_json(&Value::Object(payload)) {
            Ok(req) => req,
            Err(err_out) => {
                return Ok(PreparePackOutcome::Immediate(CliOutcome::from_tool_output(
                    err_out,
                )));
            }
        };
        (req, json_cwd)
    } else {
        (
            PackRequest {
                paths: Vec::new(),
                include: Vec::new(),
                exclude: Vec::new(),
                diff: false,
                base: None,
                staged: false,
                from_deps: None,
                include_rdeps: false,
                compress: PackCompressMode::None,
                line_numbers: true,
                exclude_tests: false,
                max_files: DEFAULT_PACK_FILES,
                max_chars: None,
            },
            None,
        )
    };

    if !paths.is_empty() {
        request.paths = paths;
    }
    if !include.is_empty() {
        request.include = include;
    }
    if !exclude.is_empty() {
        request.exclude = exclude;
    }
    if let Some(b) = base {
        request.base = Some(b);
    }
    if let Some(s) = staged {
        request.staged = s;
    }
    if diff == Some(false) && (request.base.is_some() || request.staged) {
        return Err(CliOutcome::usage_err(
            "Error: --base/--staged cannot be combined with --diff=false.",
        ));
    }
    if let Some(d) = diff {
        request.diff = d;
    } else if request.base.is_some() || request.staged {
        request.diff = true;
    }
    if let Some(fd) = from_deps {
        request.from_deps = Some(fd);
    }
    if let Some(ir) = include_rdeps {
        request.include_rdeps = ir;
    }
    if let Some(c) = compress {
        request.compress = c;
    }
    if let Some(ln) = line_numbers {
        request.line_numbers = ln;
    }
    if let Some(et) = exclude_tests {
        request.exclude_tests = et;
    }
    if let Some(mf) = max_files {
        request.max_files = mf;
    }
    if let Some(mc) = common.max_chars {
        request.max_chars = Some(mc);
    }

    if out_file.is_some() && !common.max_bytes_explicit {
        let expanded = request
            .max_chars
            .unwrap_or(DEFAULT_PACK_OUT_BYTES)
            .clamp(DEFAULT_PACK_OUT_BYTES, CLI_MAX_BYTES_CEILING);
        common.max_bytes = common.max_bytes.max(expanded);
        if request.max_chars.is_none() {
            request.max_chars = Some(common.max_bytes);
        }
    } else if let Some(mc) = request.max_chars
        && !common.max_bytes_explicit
    {
        common.max_bytes = common.max_bytes.max(mc.min(CLI_MAX_BYTES_CEILING));
    }

    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let runtime_cfg = common.runtime_config();
    Ok(PreparePackOutcome::Ready(Box::new(PreparedPackCli {
        request,
        base_cwd,
        runtime_cfg,
        no_ipc: common.no_ipc,
        out_file,
    })))
}

pub(crate) async fn run_pack_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let prepared = match prepare_pack_cli(args, stdin_override).await? {
        PreparePackOutcome::Immediate(out) => return Ok(out),
        PreparePackOutcome::Ready(p) => *p,
    };
    let outcome = if let Some(out) = try_forward_request(
        "pack_context",
        &prepared.request,
        &prepared.base_cwd,
        &prepared.runtime_cfg,
        prepared.no_ipc,
    )
    .await
    {
        out
    } else {
        let out = run_pack_context_request(
            prepared.request,
            &prepared.base_cwd,
            prepared.runtime_cfg,
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        CliOutcome::from_tool_output(out)
    };

    if outcome.exit_code == 0
        && let Some(out_path) = prepared.out_file
    {
        match write_packed_output_atomic(&out_path, &outcome.stdout) {
            Ok(bytes) => {
                let tokens = (bytes.saturating_mul(5)).div_ceil(19);
                let lines = if outcome.stdout.is_empty() {
                    0
                } else {
                    outcome.stdout.split('\n').count()
                };
                return Ok(CliOutcome::ok(format!(
                    "Wrote packed context to {} ({bytes} B, ~{tokens} tok, {lines} lines)",
                    out_path.display()
                )));
            }
            Err(err) => {
                return Err(CliOutcome::tool_err(format!("Error: {err}")));
            }
        }
    }

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn pack_cli_parses_flags_from_deps_and_out_file_guardrails() {
        let dir = std::env::temp_dir().join(format!("agyrs-pack-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();
        let out_path = dir.join("packed.md");

        let PreparePackOutcome::Ready(parsed) = prepare_pack_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--include",
                "*.rs",
                "--exclude",
                "*_test.rs",
                "--from-deps",
                "src/lib.rs",
                "--include-rdeps",
                "--compress",
                "deps",
                "--no-line-numbers",
                "--exclude-tests",
                "--max-files",
                "25",
                "--out",
                &out_path.to_string_lossy(),
            ]),
            None,
        )
        .await
        .expect("parse pack flags") else {
            panic!("expected Ready");
        };
        assert_eq!(parsed.request.paths, vec!["src/lib.rs".to_string()]);
        assert_eq!(parsed.request.include, vec!["*.rs".to_string()]);
        assert_eq!(parsed.request.exclude, vec!["*_test.rs".to_string()]);
        assert_eq!(parsed.request.from_deps, Some(1));
        assert!(parsed.request.include_rdeps);
        assert_eq!(parsed.request.compress, PackCompressMode::Deps);
        assert!(!parsed.request.line_numbers);
        assert!(parsed.request.exclude_tests);
        assert_eq!(parsed.request.max_files, 25);
        assert_eq!(parsed.runtime_cfg.inline_max_bytes, DEFAULT_PACK_OUT_BYTES);
        assert!(parsed.out_file.is_some());

        let PreparePackOutcome::Ready(with_depth) = prepare_pack_cli(
            &vec_s(&["--cwd", &cwd, "--from-deps", "3", "src/lib.rs"]),
            None,
        )
        .await
        .expect("from-deps numeric depth") else {
            panic!("expected Ready");
        };
        assert_eq!(with_depth.request.from_deps, Some(3));
        assert_eq!(with_depth.request.paths, vec!["src/lib.rs".to_string()]);

        let git_err = prepare_pack_cli(
            &vec_s(&["--cwd", &cwd, "--out", ".git/hooks/pack.md", "src"]),
            None,
        )
        .await
        .err()
        .expect("reject .git out path");
        assert_eq!(git_err.exit_code, 2);

        let git_upper_err = prepare_pack_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--out",
                &dir.join(".GIT/hooks/pre-commit").to_string_lossy(),
                "src",
            ]),
            None,
        )
        .await
        .err()
        .expect("reject case-variant .GIT out path");
        assert_eq!(git_upper_err.exit_code, 2);

        let trailing_err = prepare_pack_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--out",
                &format!("{}/", dir.join("future_dir").to_string_lossy()),
                "src",
            ]),
            None,
        )
        .await
        .err()
        .expect("reject trailing slash directory --out");
        assert_eq!(trailing_err.exit_code, 2);

        let diff_conflict = prepare_pack_cli(
            &vec_s(&["--cwd", &cwd, "--diff=false", "--base", "HEAD", "src"]),
            None,
        )
        .await
        .err()
        .expect("reject --diff=false with --base");
        assert_eq!(diff_conflict.exit_code, 2);

        // Junction pointing to .git must be blocked via canonicalize_best_effort.
        let real_git = dir.join(".git");
        let link_git = dir.join("git_junction");
        std::fs::create_dir_all(&real_git).expect("mkdir .git");
        let j_status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link_git.to_string_lossy(),
                &real_git.to_string_lossy(),
            ])
            .status()
            .expect("run mklink /J");
        if j_status.success() {
            let j_err = prepare_pack_cli(
                &vec_s(&[
                    "--cwd",
                    &cwd,
                    "--out",
                    &link_git.join("config").to_string_lossy(),
                    "src",
                ]),
                None,
            )
            .await
            .err()
            .expect("reject junction into .git");
            assert_eq!(j_err.exit_code, 2);
        }

        // Atomic write overwrites an existing file safely and preserves original on failure.
        let atomic_target = dir.join("existing.md");
        std::fs::write(&atomic_target, "original content").expect("seed existing.md");
        let bytes =
            write_packed_output_atomic(&atomic_target, "line1\r\nline2").expect("overwrite");
        assert_eq!(bytes, "line1\nline2".len());
        assert_eq!(
            std::fs::read_to_string(&atomic_target).expect("read overwritten"),
            "line1\nline2"
        );

        let mut perms = std::fs::metadata(&atomic_target)
            .expect("meta")
            .permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&atomic_target, perms).expect("set readonly");
        let err_ro = write_packed_output_atomic(&atomic_target, "should not wipe");
        assert!(err_ro.is_err(), "readonly target rename should fail");
        assert_eq!(
            std::fs::read_to_string(&atomic_target).expect("preserved after failed rename"),
            "line1\nline2",
            "existing file must NOT be deleted when rename fails"
        );
        let mut rw_perms = std::fs::metadata(&atomic_target)
            .expect("meta")
            .permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        rw_perms.set_readonly(false);
        let _ = std::fs::set_permissions(&atomic_target, rw_perms);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

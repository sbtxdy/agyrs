//! `agyrs pack` CLI subcommand adapter (`pack_context`) with CLI-only `--out` file write.

use super::clap_args::{
    CommonClapArgs, ExcludeTestsArg, GitDiffSeedArgs, JsonRequestLoad, MaxFilesArg, PathFlagsArgs,
    load_json_request, normalize_from_deps_args, parse_cli_bool, parse_ranged_int,
    parse_subcommand_args, resolve_negatable_bool,
};
use super::help::subcommand_help_text;
use super::options::{
    CLI_MAX_BYTES_CEILING, CliOutcome, insert_opt, resolve_cli_cwd, try_forward_cli_ipc_in_dir,
};
use agyrs_analyze::{
    DEFAULT_PACK_FILES, MAX_DEP_GRAPH_DEPTH, MAX_PACK_FILES, MIN_DEP_GRAPH_DEPTH, MIN_PACK_FILES,
    PackCompressMode, PackRequest, parse_pack_compress_mode, parse_pack_from_json,
    run_pack_context_request,
};
use agyrs_core::paths::{
    canonicalize_best_effort, has_windows_ntfs_ads, is_windows_drive_relative_path,
    is_windows_reserved_device_path, resolve_path, to_windows_io_path,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{Args, Parser};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) const DEFAULT_PACK_OUT_BYTES: usize = 512 * 1024;

fn parse_from_deps(raw: &str) -> Result<usize, String> {
    parse_ranged_int(raw, "--from-deps", MIN_DEP_GRAPH_DEPTH, MAX_DEP_GRAPH_DEPTH)
}

#[derive(Debug, Default, Args)]
pub(super) struct PackFlags {
    #[arg(long, allow_hyphen_values = true)]
    pub include: Vec<String>,
    #[arg(long, allow_hyphen_values = true)]
    pub exclude: Vec<String>,
    #[arg(long, require_equals = true, value_parser = parse_from_deps)]
    pub from_deps: Option<usize>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub include_rdeps: Option<bool>,
    #[arg(long, value_parser = parse_pack_compress_mode)]
    pub compress: Option<PackCompressMode>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub line_numbers: Option<bool>,
    #[arg(long, overrides_with = "line_numbers")]
    pub no_line_numbers: bool,
}

impl PackFlags {
    pub(super) fn resolved_line_numbers(&self) -> Option<bool> {
        resolve_negatable_bool(self.line_numbers, self.no_line_numbers)
    }

    pub(super) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        if !self.include.is_empty() {
            payload.insert("include".to_string(), json!(self.include));
        }
        if !self.exclude.is_empty() {
            payload.insert("exclude".to_string(), json!(self.exclude));
        }
        insert_opt(payload, "from_deps", self.from_deps);
        insert_opt(payload, "include_rdeps", self.include_rdeps);
        insert_opt(
            payload,
            "compress",
            self.compress.map(PackCompressMode::as_str),
        );
        insert_opt(payload, "line_numbers", self.resolved_line_numbers());
    }
}

#[derive(Debug, Parser)]
pub(super) struct PackCliArgs {
    #[command(flatten)]
    path_flags: PathFlagsArgs,
    #[command(flatten)]
    git: GitDiffSeedArgs,
    #[command(flatten)]
    flags: PackFlags,
    #[arg(long, overrides_with = "from_deps")]
    deps: bool,
    #[command(flatten)]
    exclude_tests: ExcludeTestsArg,
    #[command(flatten)]
    max_files: MaxFilesArg,
    #[arg(short = 'o', long, allow_hyphen_values = true)]
    out: Option<String>,
    #[command(flatten)]
    common: CommonClapArgs,
    paths: Vec<String>,
}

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

fn validate_and_resolve_out_file(raw: &str, base_cwd: &Path) -> Result<PathBuf, CliOutcome> {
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
    if has_windows_ntfs_ads(trimmed) {
        return Err(CliOutcome::usage_err(format!(
            "Error: Windows NTFS alternate data stream path is not allowed for --out: {trimmed:?}"
        )));
    }
    let abs = resolve_path(trimmed, base_cwd);
    let canon = canonicalize_best_effort(&abs);
    if is_git_internal_path(&abs) || is_git_internal_path(&canon) {
        return Err(CliOutcome::usage_err(format!(
            "Error: refusing to write --out inside .git directory: {}",
            abs.display()
        )));
    }
    let abs_io = to_windows_io_path(&abs);
    if std::fs::symlink_metadata(abs_io.as_ref()).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(CliOutcome::usage_err(format!(
            "Error: refusing to overwrite symbolic link --out target: {}",
            abs.display()
        )));
    }
    if abs_io.is_dir() || canon.is_dir() {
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
        std::fs::create_dir_all(to_windows_io_path(parent).as_ref())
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
    let tmp_path = parent.join(format!(".{file_name}.agy-tmp-{}-{seq}", std::process::id()));
    let tmp_io = to_windows_io_path(&tmp_path);
    let path_io = to_windows_io_path(path);
    std::fs::write(tmp_io.as_ref(), lf.as_bytes()).map_err(|e| {
        format!(
            "failed to write temporary file '{}': {e}",
            tmp_path.display()
        )
    })?;
    if let Err(err) = std::fs::rename(tmp_io.as_ref(), path_io.as_ref()) {
        let _ = std::fs::remove_file(tmp_io.as_ref());
        return Err(format!("failed to rename to '{}': {err}", path.display()));
    }
    Ok(byte_len)
}

pub(super) fn parse_pack_args(args: &[String]) -> Result<Option<PackCliArgs>, CliOutcome> {
    let normalized = normalize_from_deps_args(args);
    let Some(cli) = parse_subcommand_args::<PackCliArgs>("pack", &normalized)? else {
        return Ok(None);
    };
    if let Some(mf) = cli.max_files.max_files
        && !(MIN_PACK_FILES..=MAX_PACK_FILES).contains(&mf)
    {
        return Err(CliOutcome::usage_err(format!(
            "Error: option '--max-files' must be in range {MIN_PACK_FILES}..={MAX_PACK_FILES} (got {mf})."
        )));
    }
    Ok(Some(cli))
}

async fn prepare_pack_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PreparePackOutcome, CliOutcome> {
    let Some(cli) = parse_pack_args(args)? else {
        return Ok(PreparePackOutcome::Immediate(CliOutcome::ok(
            subcommand_help_text("pack").unwrap_or(""),
        )));
    };

    let mut paths = cli.path_flags.path_flags;
    paths.extend(cli.paths);
    let from_deps = if cli.deps {
        Some(1)
    } else {
        cli.flags.from_deps
    };
    let line_numbers = cli.flags.resolved_line_numbers();
    let mut common = cli.common.into_common_flags();

    let wants_json = common.json_file.is_some() || common.json_stdin;
    let (mut request, json_cwd) = if wants_json {
        if !paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional paths with --json-file / --json-stdin.",
            ));
        }
        match load_json_request(
            &mut common,
            stdin_override,
            "pack",
            None,
            "Error: `pack` JSON input must be an object.",
            parse_pack_from_json,
        )
        .await?
        {
            JsonRequestLoad::Ready(req, cwd) => (req, cwd),
            JsonRequestLoad::ToolError(out) => return Ok(PreparePackOutcome::Immediate(out)),
        }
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

    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let out_file = match cli.out.as_deref() {
        Some(raw) => Some(validate_and_resolve_out_file(raw, &base_cwd)?),
        None => None,
    };

    if !paths.is_empty() {
        request.paths = paths;
    }
    if !cli.flags.include.is_empty() {
        request.include = cli.flags.include;
    }
    if !cli.flags.exclude.is_empty() {
        request.exclude = cli.flags.exclude;
    }
    cli.git
        .apply_to(&mut request.base, &mut request.staged, &mut request.diff)?;
    if let Some(fd) = from_deps {
        request.from_deps = Some(fd);
    }
    if let Some(ir) = cli.flags.include_rdeps {
        request.include_rdeps = ir;
    }
    if let Some(c) = cli.flags.compress {
        request.compress = c;
    }
    if let Some(ln) = line_numbers {
        request.line_numbers = ln;
    }
    if let Some(et) = cli.exclude_tests.exclude_tests {
        request.exclude_tests = et;
    }
    if let Some(mf) = cli.max_files.max_files {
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
    run_pack_cli_with_ipc_dir(args, stdin_override, None).await
}

async fn run_pack_cli_with_ipc_dir(
    args: &[String],
    stdin_override: Option<&str>,
    ipc_runtime_dir: Option<&Path>,
) -> Result<CliOutcome, CliOutcome> {
    let prepared = match prepare_pack_cli(args, stdin_override).await? {
        PreparePackOutcome::Immediate(out) => return Ok(out),
        PreparePackOutcome::Ready(p) => *p,
    };
    let forwarded = if !prepared.no_ipc
        && let Ok(mut payload) = serde_json::to_value(&prepared.request)
        && let Some(obj) = payload.as_object_mut()
    {
        try_forward_cli_ipc_in_dir(
            "pack_context",
            obj,
            &prepared.base_cwd,
            &prepared.runtime_cfg,
            prepared.no_ipc,
            ipc_runtime_dir,
        )
        .await
    } else {
        None
    };
    let outcome = if let Some(out) = forwarded {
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
                if !prepared.no_ipc {
                    let canon_base = canonicalize_best_effort(&prepared.base_cwd);
                    let canon_out = canonicalize_best_effort(&out_path);
                    let notify_cwd =
                        if agyrs_core::paths::rel_posix_under(&prepared.base_cwd, &out_path)
                            .is_some()
                            || agyrs_core::paths::rel_posix_under(&canon_base, &canon_out).is_some()
                        {
                            prepared.base_cwd.as_path()
                        } else {
                            out_path.parent().unwrap_or(prepared.base_cwd.as_path())
                        };
                    if let Some(dir) = ipc_runtime_dir {
                        crate::ipc::client::notify_external_writes_in_dir(
                            notify_cwd,
                            std::slice::from_ref(&out_path),
                            Some(dir),
                        )
                        .await;
                    } else {
                        crate::ipc::client::notify_external_write(notify_cwd, &out_path).await;
                    }
                }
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

        for sep in ["/", "\\"] {
            let trailing_err = prepare_pack_cli(
                &vec_s(&[
                    "--cwd",
                    &cwd,
                    "--out",
                    &format!("{}{sep}", dir.join("future_dir").to_string_lossy()),
                    "src",
                ]),
                None,
            )
            .await
            .err()
            .expect("reject trailing separator directory --out");
            assert_eq!(trailing_err.exit_code, 2);
        }

        let PreparePackOutcome::Ready(cached_pack) =
            prepare_pack_cli(&vec_s(&["--cwd", &cwd, "--cached"]), None)
                .await
                .expect("parse pack --cached")
        else {
            panic!("expected Ready");
        };
        assert!(cached_pack.request.staged);
        assert!(cached_pack.request.diff);

        let PreparePackOutcome::Ready(cached_override) = prepare_pack_cli(
            &vec_s(&["--cwd", &cwd, "--cached=false", "--json-stdin"]),
            Some(r#"{"staged":true,"paths":["src"]}"#),
        )
        .await
        .expect("override staged with --cached=false") else {
            panic!("expected Ready");
        };
        assert!(!cached_override.request.staged);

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
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "Windows test cleanup: clears readonly before removing temp dir"
        )]
        rw_perms.set_readonly(false);
        let _ = std::fs::set_permissions(&atomic_target, rw_perms);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pack_out_resolves_relative_to_cwd_and_notifies_resident_ipc_cache() {
        use crate::ipc::client::try_forward_tool_in_dir;
        use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
        use crate::protocol::McpServer;
        use crate::tools::register_tools_with_mode;
        use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine, is_agy_transient_file};
        use serde_json::{Map, json};

        let pid = std::process::id();
        assert!(is_agy_transient_file(&format!(
            ".bundle.md.agy-tmp-{pid}-0"
        )));

        let proc_cwd = std::env::current_dir().expect("process cwd");
        let base = std::env::temp_dir().join(format!("agyrs-pack-out-ipc-{pid}"));
        let ws = base.join("ws");
        let outside = base.join("outside");
        let ipc_dir = base.join("rt");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(ws.join("src")).expect("mkdir ws/src");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        std::fs::create_dir_all(&ipc_dir).expect("mkdir ipc_dir");
        assert_ne!(
            canonicalize_best_effort(&proc_cwd),
            canonicalize_best_effort(&ws)
        );

        let src_lib = ws.join("src/lib.rs");
        let bundle_path = ws.join("bundle.md");
        let outside_bundle = outside.join("ext_bundle.md");
        std::fs::write(
            &src_lib,
            "pub fn pack_probe_v1() -> &'static str {\n    \"PACK_LIVE_V1\"\n}\n",
        )
        .expect("write src/lib.rs v1");
        std::fs::write(&bundle_path, "STALE_BUNDLE_BEFORE_PACK\n").expect("seed bundle.md");
        std::fs::write(&outside_bundle, "STALE_OUTSIDE_BEFORE_PACK\n").expect("seed ext_bundle.md");

        let server = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
        let handle = start_ipc_server_with_options(
            Arc::clone(&server),
            IpcServerOptions {
                runtime_dir: Some(ipc_dir.clone()),
                initial_roots: Some(vec![ws.clone(), outside.clone()]),
                plugin_root: None,
                process_creation_100ns: None,
                ..Default::default()
            },
        )
        .await
        .expect("start ipc server");

        let search_in = |pattern: &str, path: &str| -> Map<String, Value> {
            json!({
                "queries": [{ "type": "text", "pattern": pattern, "path": path }]
            })
            .as_object()
            .expect("search obj")
            .clone()
        };
        let read_file_args = |path: &str| -> Map<String, Value> {
            json!({ "slices": [{ "path": path }] })
                .as_object()
                .expect("read obj")
                .clone()
        };

        // Warm resident IPC WorkspaceEngine + AST cache before `pack --out`.
        let warm_search = try_forward_tool_in_dir(
            "batch_search",
            &search_in("STALE_BUNDLE_BEFORE_PACK", "bundle.md"),
            &ws,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("warm IPC search");
        assert!(
            warm_search.text.contains("bundle.md"),
            "{}",
            warm_search.text
        );
        let warm_read = try_forward_tool_in_dir(
            "read_slices",
            &read_file_args("bundle.md"),
            &ws,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("warm IPC read");
        assert!(
            warm_read.text.contains("STALE_BUNDLE_BEFORE_PACK"),
            "{}",
            warm_read.text
        );
        let warm_outside = try_forward_tool_in_dir(
            "batch_search",
            &search_in("STALE_OUTSIDE_BEFORE_PACK", "ext_bundle.md"),
            &outside,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("warm outside IPC search");
        assert!(
            warm_outside.text.contains("ext_bundle.md"),
            "{}",
            warm_outside.text
        );

        let canon_bundle = canonicalize_best_effort(&bundle_path);
        let fp_before = FileFingerprint::from_path(&canon_bundle).expect("stat bundle before");
        WorkspaceEngine::global().ast_cache().put_outline_canonical(
            &canon_bundle,
            fp_before,
            Arc::from("STALE_BUNDLE_BEFORE_PACK\n"),
            Arc::from([]),
        );
        assert!(
            WorkspaceEngine::global()
                .ast_cache()
                .get_outline_canonical(&canon_bundle, fp_before)
                .is_some()
        );

        // 1. CLI `--cwd` + relative `--out bundle.md` writes inside `ws` (never process cwd)
        //    and immediately invalidates resident IPC cache for `search` and `read_slices`.
        let ws_str = ws.to_string_lossy().into_owned();
        let cli_out = run_pack_cli_with_ipc_dir(
            &vec_s(&["--cwd", &ws_str, "--out", "bundle.md", "src/lib.rs"]),
            None,
            Some(&ipc_dir),
        )
        .await
        .expect("cli pack --out");
        assert_eq!(cli_out.exit_code, 0, "stderr: {}", cli_out.stderr);
        assert!(
            !proc_cwd.join("bundle.md").exists(),
            "relative --out must never write into process current_dir"
        );
        assert!(bundle_path.is_file());
        assert!(
            WorkspaceEngine::global()
                .ast_cache()
                .get_outline_canonical(&canon_bundle, fp_before)
                .is_none(),
            "pack --out must invalidate stale AST cache via IPC"
        );

        let fresh_search = try_forward_tool_in_dir(
            "batch_search",
            &search_in("PACK_LIVE_V1", "bundle.md"),
            &ws,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("immediate IPC search after pack --out");
        assert!(
            !fresh_search.is_error
                && fresh_search.text.contains("bundle.md")
                && fresh_search.text.contains("PACK_LIVE_V1"),
            "IPC search must observe overwritten --out immediately:\n{}",
            fresh_search.text
        );
        let stale_gone = try_forward_tool_in_dir(
            "batch_search",
            &search_in("STALE_BUNDLE_BEFORE_PACK", "bundle.md"),
            &ws,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("immediate stale check");
        assert!(
            stale_gone.text.contains("(no matches)"),
            "IPC search must not return stale text after pack --out:\n{}",
            stale_gone.text
        );
        let fresh_read = try_forward_tool_in_dir(
            "read_slices",
            &read_file_args("bundle.md"),
            &ws,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("immediate IPC read_slices after pack --out");
        assert!(
            !fresh_read.is_error
                && fresh_read.text.contains("PACK_LIVE_V1")
                && !fresh_read.text.contains("STALE_BUNDLE_BEFORE_PACK"),
            "IPC read_slices must read new --out content immediately:\n{}",
            fresh_read.text
        );

        // 2. `--json-stdin` `"cwd"` + relative nested `--out` resolves relative to JSON cwd.
        std::fs::write(
            &src_lib,
            "pub fn pack_probe_v2() -> &'static str {\n    \"PACK_LIVE_V2\"\n}\n",
        )
        .expect("write src/lib.rs v2");
        let nested_rel = format!("pack_sub_{pid}/nested.md");
        let json_payload = json!({ "cwd": ws_str, "paths": ["src/lib.rs"] }).to_string();
        let json_out = run_pack_cli_with_ipc_dir(
            &vec_s(&["--json-stdin", "--out", &nested_rel]),
            Some(&json_payload),
            Some(&ipc_dir),
        )
        .await
        .expect("json-stdin pack --out");
        assert_eq!(json_out.exit_code, 0, "stderr: {}", json_out.stderr);
        assert!(
            !proc_cwd.join(&nested_rel).exists(),
            "relative --out with JSON cwd must never write into process current_dir"
        );
        assert!(ws.join(&nested_rel).is_file());

        let nested_search = try_forward_tool_in_dir(
            "batch_search",
            &search_in("PACK_LIVE_V2", &nested_rel),
            &ws,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("IPC search for newly created nested --out");
        assert!(
            nested_search.text.contains("nested.md") && nested_search.text.contains("PACK_LIVE_V2"),
            "{}",
            nested_search.text
        );
        let nested_read = try_forward_tool_in_dir(
            "read_slices",
            &read_file_args(&nested_rel),
            &ws,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("IPC read_slices for newly created nested --out");
        assert!(
            nested_read.text.contains("PACK_LIVE_V2"),
            "{}",
            nested_read.text
        );

        // 3. `--out` targeting a sibling root outside `base_cwd` notifies `out_path.parent()`.
        let ext_out = run_pack_cli_with_ipc_dir(
            &vec_s(&[
                "--cwd",
                &ws_str,
                "--out",
                "../outside/ext_bundle.md",
                "src/lib.rs",
            ]),
            None,
            Some(&ipc_dir),
        )
        .await
        .expect("outside --out pack");
        assert_eq!(ext_out.exit_code, 0, "stderr: {}", ext_out.stderr);
        assert!(outside_bundle.is_file());
        let ext_search = try_forward_tool_in_dir(
            "batch_search",
            &search_in("PACK_LIVE_V2", "ext_bundle.md"),
            &outside,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("IPC search on sibling root after pack --out");
        assert!(
            ext_search.text.contains("ext_bundle.md") && ext_search.text.contains("PACK_LIVE_V2"),
            "{}",
            ext_search.text
        );

        handle.shutdown().await;
        let _ = std::fs::remove_dir_all(&base);
    }
}

//! Global host switches shared by serve and schema.
use crate::registry::{CODEX_TOOL_PREFIX, Profile, Registry};
use agyrs_core::env_flags::{
    APP_BOOL_ENV_VARS, SHELL_BOOL_ENV_VARS, parse_env_bool, read_optional_env_bool,
    validate_bool_env_vars,
};
use agyrs_core::limits::HostKind;
use agyrs_core::paths::{canonicalize_best_effort, resolve_path};
use agyrs_mcp::cli::split_flag;
use agyrs_mcp::ipc::ENV_SESSION_IPC;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct Options {
    pub profile: Profile,
    pub schema_host: Option<HostKind>,
    pub tools: Option<String>,
    pub eager: Option<String>,
    pub read_only: bool,
    pub ipc: bool,
    pub hot_reload: bool,
    pub hot_reload_worker: bool,
    pub workspace: Option<PathBuf>,
    pub explicit_workspace: bool,
    pub read_only_dirs: Vec<PathBuf>,
    pub writable_dirs: Vec<PathBuf>,
    pub command: Option<String>,
    pub args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HotReloadEnv {
    Unset,
    Enabled,
    Disabled,
}

fn parse_hot_reload_env(raw: Option<&str>) -> Result<HotReloadEnv, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(HotReloadEnv::Unset);
    };
    if parse_env_bool("AGYRS_HOT_RELOAD", trimmed)? {
        Ok(HotReloadEnv::Enabled)
    } else {
        Ok(HotReloadEnv::Disabled)
    }
}

enum HostFlagStep {
    Consumed,
    DoubleDash,
    Other,
}

fn step_host_flag(args: &[String], i: &mut usize) -> HostFlagStep {
    if args[*i] == "--" {
        return HostFlagStep::DoubleDash;
    }
    let (flag, inline) = split_flag(&args[*i]);
    if matches!(
        flag,
        "--profile"
            | "--tools"
            | "--eager-tools"
            | "--workspace"
            | "--writable-dir"
            | "--read-only-dir"
    ) {
        if inline.is_some() {
            *i += 1;
            return HostFlagStep::Consumed;
        }
        if *i + 1 < args.len() {
            *i += 2;
            return HostFlagStep::Consumed;
        }
        return HostFlagStep::Other;
    }
    if inline.is_none()
        && matches!(
            flag,
            "--read-only" | "--ipc" | "--hot-reload" | "--hot-reload-worker"
        )
    {
        *i += 1;
        return HostFlagStep::Consumed;
    }
    HostFlagStep::Other
}

fn consume_host_flags(args: &[String]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        match step_host_flag(args, &mut i) {
            HostFlagStep::Consumed => {}
            HostFlagStep::DoubleDash => return None,
            HostFlagStep::Other => break,
        }
    }
    Some(i)
}

fn is_schema_help_tail(tail: &[String]) -> bool {
    let mut seen_target = false;
    let mut i = 0;
    while i < tail.len() {
        match step_host_flag(tail, &mut i) {
            HostFlagStep::Consumed => continue,
            HostFlagStep::DoubleDash => return false,
            HostFlagStep::Other => {}
        }
        let (flag, inline) = split_flag(&tail[i]);
        if flag == "--host" {
            i += if inline.is_some() { 1 } else { 2 };
        } else if flag == "--pretty" || tail[i] == "--skills" || tail[i] == "--manifest" {
            i += 1;
        } else if matches!(tail[i].as_str(), "-h" | "--help") {
            return true;
        } else if !tail[i].starts_with('-') && !seen_target {
            seen_target = true;
            i += 1;
        } else {
            return false;
        }
    }
    false
}

fn is_help_invocation(args: &[String]) -> bool {
    let Some(i) = consume_host_flags(args) else {
        return false;
    };
    let rest = &args[i..];
    match rest {
        [first, ..] if matches!(first.as_str(), "-h" | "--help" | "help") => true,
        [cmd, tail @ ..] if cmd == "mcp" => consume_host_flags(tail).is_some_and(|offset| {
            matches!(tail.get(offset).map(String::as_str), Some("-h" | "--help"))
        }),
        [cmd, tail @ ..] if cmd == "schema" => is_schema_help_tail(tail),
        [cmd, sub, flag]
            if cmd == "audit" && sub == "clean" && matches!(flag.as_str(), "-h" | "--help") =>
        {
            true
        }
        [cmd, flag] if !cmd.starts_with('-') && matches!(flag.as_str(), "-h" | "--help") => true,
        _ => false,
    }
}

impl Options {
    pub fn parse(args: Vec<String>) -> Result<Self, String> {
        let (ipc, hot_reload_raw) = if is_help_invocation(&args) {
            (false, None)
        } else {
            validate_bool_env_vars(APP_BOOL_ENV_VARS)?;
            validate_bool_env_vars(SHELL_BOOL_ENV_VARS)?;
            (
                read_optional_env_bool(ENV_SESSION_IPC)?.unwrap_or(false),
                std::env::var("AGYRS_HOT_RELOAD").ok(),
            )
        };
        Self::parse_with_env(
            args,
            ipc,
            hot_reload_raw.as_deref(),
            std::env::var_os("AGYRS_WORKSPACE")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
        )
    }

    fn parse_with_env(
        args: Vec<String>,
        ipc: bool,
        hot_reload_raw: Option<&str>,
        workspace: Option<PathBuf>,
    ) -> Result<Self, String> {
        let hot_reload_env = parse_hot_reload_env(hot_reload_raw)?;
        let mut options = Self {
            ipc,
            hot_reload: matches!(hot_reload_env, HotReloadEnv::Enabled),
            workspace,
            ..Self::default()
        };
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            if arg == "--" {
                if options.command.is_none() || options.command.as_deref() == Some("mcp") {
                    return Err("Unexpected -- delimiter for MCP server.".into());
                }
                options.args.push(arg);
                options.args.extend(iter);
                break;
            }
            let (flag, inline) = split_flag(&arg);
            let mut take = || {
                inline
                    .map(str::to_owned)
                    .or_else(|| iter.next())
                    .filter(|v| !v.trim().is_empty())
                    .ok_or_else(|| format!("{flag} requires a non-empty value."))
            };
            let server = options.command.as_deref().is_none_or(|s| s == "mcp");
            match flag {
                "--host" if options.command.as_deref() == Some("schema") => {
                    if options.schema_host.is_some() {
                        return Err("Specify --host only once.".into());
                    }
                    let raw = take()?;
                    options.schema_host =
                        Some(HostKind::parse_override(&raw).ok_or_else(|| {
                            format!(
                                "Unknown --host '{raw}'. Expected codex, antigravity or generic."
                            )
                        })?);
                }
                "--profile" => options.profile = Profile::parse(&take()?)?,
                "--tools" => options.tools = Some(take()?),
                "--eager-tools" => options.eager = Some(take()?),
                "--read-only" if inline.is_none() => options.read_only = true,
                "--ipc" if server && inline.is_none() => options.ipc = true,
                "--hot-reload" if server && inline.is_none() => match hot_reload_env {
                    HotReloadEnv::Unset | HotReloadEnv::Enabled => options.hot_reload = true,
                    HotReloadEnv::Disabled => {}
                },
                "--hot-reload-worker" if server && inline.is_none() => {
                    options.hot_reload_worker = true;
                }
                "--workspace" if server => {
                    options.workspace = Some(PathBuf::from(take()?));
                    options.explicit_workspace = true;
                }
                "--writable-dir" if server => options.writable_dirs.push(PathBuf::from(take()?)),
                "--read-only-dir" if server => options.read_only_dirs.push(PathBuf::from(take()?)),
                _ if options.command.is_none()
                    && (!arg.starts_with('-')
                        || matches!(
                            arg.as_str(),
                            "--help" | "-h" | "--version" | "-v" | "-V" | "--build-info"
                        )) =>
                {
                    let parse_host_options = matches!(arg.as_str(), "mcp" | "schema");
                    options.command = Some(arg);
                    if !parse_host_options {
                        // All remaining tokens belong to this command (including its child argv).
                        options.args.extend(iter);
                        break;
                    }
                }
                _ if options.command.is_none() => {
                    return Err(format!("Unknown MCP option '{arg}'. Run agyrs mcp --help."));
                }
                _ => options.args.push(arg),
            }
        }
        if options.command.as_deref() == Some("schema") {
            if options.schema_host.is_none()
                && options
                    .args
                    .iter()
                    .any(|arg| arg.starts_with(CODEX_TOOL_PREFIX))
            {
                options.schema_host = Some(HostKind::Codex);
            }
            // Only schema previews use the Codex plugin defaults. The normal registry
            // selection still applies --profile, --read-only and explicit filters.
            if options.schema_host == Some(HostKind::Codex) && options.tools.is_none() {
                options.tools = Some(Registry::codex_default_tools().join(","));
            }
        }
        if options.hot_reload_worker {
            options.hot_reload = false;
        }
        Ok(options)
    }

    pub fn configure_workspace(&mut self) -> Result<(), String> {
        if self.workspace.is_none()
            && self.read_only_dirs.is_empty()
            && self.writable_dirs.is_empty()
        {
            return Ok(());
        }
        let cwd = std::env::current_dir()
            .map_err(|e| format!("Cannot determine working directory: {e}"))?;
        let resolve = |dir: &Path, base: &Path, flag: &str| -> Result<PathBuf, String> {
            let path = canonicalize_best_effort(&resolve_path(&dir.to_string_lossy(), base));
            if path.is_dir() {
                Ok(path)
            } else {
                Err(format!(
                    "{flag} path is not an existing directory: {}",
                    dir.display()
                ))
            }
        };
        self.workspace = self
            .workspace
            .as_ref()
            .map(|dir| resolve(dir, &cwd, "--workspace"))
            .transpose()?;
        let root = self.workspace.as_deref().unwrap_or(&cwd);
        agyrs_edits::set_process_writable_dirs(root, &self.writable_dirs)?;
        let dirs = self
            .read_only_dirs
            .iter()
            .map(|d| resolve(d, root, "--read-only-dir"))
            .collect::<Result<Vec<_>, _>>()?;
        if !dirs.is_empty() {
            agyrs_edits::set_process_read_only_dirs(dirs.clone());
            self.read_only_dirs = dirs;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_subcommand_arguments_that_resemble_host_switches() {
        let parse = |args: &[&str]| {
            Options::parse(args.iter().map(|s| (*s).to_owned()).collect()).expect("valid")
        };
        let verify = parse(&[
            "--profile",
            "code",
            "verify",
            "program",
            "--help",
            "--tools",
            "all",
        ]);
        assert_eq!(verify.profile, Profile::Code);
        assert_eq!(verify.args, ["program", "--help", "--tools", "all"]);
        let apply = parse(&[
            "apply",
            "--verify",
            "--profile",
            "--tools",
            "apply_edits",
            "--json-file",
            "--help",
        ]);
        assert_eq!(apply.profile, Profile::All);
        assert_eq!(apply.tools, None);
        assert!(!apply.read_only);
        assert_eq!(
            apply.args,
            [
                "--verify",
                "--profile",
                "--tools",
                "apply_edits",
                "--json-file",
                "--help",
            ]
        );

        let sup = parse(&["mcp", "--ipc", "--hot-reload"]);
        assert!(sup.ipc);
        assert!(sup.hot_reload);
        assert!(!sup.hot_reload_worker);

        let worker = parse(&["mcp", "--hot-reload", "--hot-reload-worker"]);
        assert!(worker.hot_reload_worker);
        assert!(!worker.hot_reload);

        let reload = parse(&[
            "reload",
            "--plugin-dir",
            r"C:\plugins\agyrs",
            "--force",
            "--json",
        ]);
        assert_eq!(reload.command.as_deref(), Some("reload"));
        assert_eq!(
            reload.args,
            ["--plugin-dir", r"C:\plugins\agyrs", "--force", "--json"]
        );
    }

    #[test]
    fn hot_reload_env_explicit_disable_overrides_flag_without_affecting_worker() {
        let parse_env = |args: &[&str], hot_reload_raw: Option<&str>| {
            Options::parse_with_env(
                args.iter().map(|s| (*s).to_owned()).collect(),
                false,
                hot_reload_raw,
                None,
            )
            .expect("valid")
        };

        assert_eq!(parse_hot_reload_env(None), Ok(HotReloadEnv::Unset));
        assert_eq!(parse_hot_reload_env(Some("")), Ok(HotReloadEnv::Unset));
        assert!(parse_hot_reload_env(Some("invalid")).is_err());
        assert!(
            Options::parse_with_env(vec!["mcp".to_string()], false, Some("banana"), None,).is_err()
        );
        for enabled in ["1", "true", " TRUE ", "yes", "On"] {
            assert_eq!(
                parse_hot_reload_env(Some(enabled)),
                Ok(HotReloadEnv::Enabled)
            );
        }
        for disabled in ["0", "false", " FALSE ", "no", "Off"] {
            assert_eq!(
                parse_hot_reload_env(Some(disabled)),
                Ok(HotReloadEnv::Disabled)
            );
        }

        let unset_plain = parse_env(&["mcp", "--ipc"], None);
        assert!(!unset_plain.hot_reload);
        assert!(!unset_plain.hot_reload_worker);

        let unset_flag = parse_env(&["mcp", "--hot-reload", "--ipc"], None);
        assert!(unset_flag.hot_reload);
        assert!(!unset_flag.hot_reload_worker);

        let env_enabled = parse_env(&["mcp", "--ipc"], Some("1"));
        assert!(env_enabled.hot_reload);
        assert!(!env_enabled.hot_reload_worker);

        let env_enabled_worker = parse_env(&["mcp", "--hot-reload-worker"], Some("1"));
        assert!(!env_enabled_worker.hot_reload);
        assert!(env_enabled_worker.hot_reload_worker);

        for disabled in ["0", "false", "FALSE", " no ", "off"] {
            let opted_out = parse_env(&["mcp", "--hot-reload", "--ipc"], Some(disabled));
            assert!(opted_out.ipc);
            assert!(
                !opted_out.hot_reload,
                "AGYRS_HOT_RELOAD={disabled} must disable --hot-reload"
            );
            assert!(!opted_out.hot_reload_worker);

            let worker = parse_env(
                &["mcp", "--hot-reload", "--hot-reload-worker"],
                Some(disabled),
            );
            assert!(!worker.hot_reload);
            assert!(
                worker.hot_reload_worker,
                "AGYRS_HOT_RELOAD={disabled} must not suppress --hot-reload-worker"
            );
        }
    }

    #[test]
    fn apply_subcommand_does_not_swallow_mcp_server_flags() {
        let parse = |args: &[&str]| {
            Options::parse(args.iter().map(|s| (*s).to_owned()).collect()).expect("valid")
        };

        let trailing = parse(&[
            "apply",
            "--read-only",
            "--profile",
            "code",
            "--tools",
            "apply_edits",
            "--eager-tools",
            "none",
        ]);
        assert_eq!(trailing.command.as_deref(), Some("apply"));
        assert!(!trailing.read_only);
        assert_eq!(trailing.profile, Profile::All);
        assert_eq!(trailing.tools, None);
        assert_eq!(trailing.eager, None);
        assert_eq!(
            trailing.args,
            [
                "--read-only",
                "--profile",
                "code",
                "--tools",
                "apply_edits",
                "--eager-tools",
                "none",
            ]
        );

        let leading = parse(&[
            "--profile",
            "code",
            "--tools",
            "apply_edits",
            "apply",
            "--dry-run",
        ]);
        assert_eq!(leading.command.as_deref(), Some("apply"));
        assert_eq!(leading.profile, Profile::Code);
        assert_eq!(leading.tools.as_deref(), Some("apply_edits"));
        assert_eq!(leading.args, ["--dry-run"]);
    }

    #[test]
    fn help_invocation_detects_root_subcommand_and_prefixed_help_without_false_positives() {
        let to_args = |items: &[&str]| items.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        for yes in [
            &["--help"][..],
            &["-h"],
            &["help"],
            &["help", "search"],
            &["mcp", "--help"],
            &["mcp", "--read-only", "--help"],
            &["schema", "--help"],
            &["schema", "--pretty", "--help"],
            &["schema", "--skills", "--help"],
            &["schema", "--manifest", "--help"],
            &["schema", "--host", "codex", "job_wait", "--help"],
            &["schema", "--host=codex", "--help"],
            &["schema", "--read-only", "search", "--help"],
            &["audit", "clean", "--help"],
            &["search", "--help"],
            &["apply", "-h"],
            &["--profile", "code", "search", "--help"],
            &["--profile=code", "--read-only", "read", "-h"],
            &["--read-only", "--help"],
        ] {
            assert!(
                is_help_invocation(&to_args(yes)),
                "expected true for {yes:?}"
            );
        }
        for no in [
            &["verify", "program", "--help"][..],
            &["apply", "--json-file", "--help"],
            &["search", "--", "--help"],
            &["schema", "--", "--help"],
            &["schema", "--host", "--help"],
            &["mcp", "--host=codex", "--help"],
            &["--", "--help"],
            &["mcp", "--ipc"],
            &["search", "foo"],
        ] {
            assert!(
                !is_help_invocation(&to_args(no)),
                "expected false for {no:?}"
            );
        }
    }
}

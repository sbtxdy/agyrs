//! Canonical MCP tool catalog, runtime tool filter, annotations and guidance text.

use serde::Serialize;
use std::borrow::Cow;

pub const TOOL_NAMES: [&str; 7] = [
    "exec",
    "exec_batch",
    "job_start",
    "log_read",
    "job_wait",
    "job_list",
    "job_kill",
];

pub const EAGER_TOOLS: [&str; 3] = ["exec", "exec_batch", "log_read"];

pub const READ_ONLY_TOOLS: [&str; 3] = ["log_read", "job_wait", "job_list"];

pub const INSTRUCTIONS: &str = concat!(
    "Windows native shell (Git Bash, PowerShell 7, Python, WSL 2) MCP server. Runs with full user permissions outside any sandbox.\n",
    "Pass cwd for project commands. Use bash, pwsh or python on Windows drives, and wsl for Linux filesystems or explicit WSL tasks.\n",
    "Chain dependent commands in exec, use exec_batch for 2-16 independent commands, job_start/job_wait/job_kill for background tasks, and log_read for snapshots or paging.\n",
    "MSYS path conversion is off by default (use cygpath -m for native programs). Follow hint and read_hint; run CLI `agyrs doctor|wsl-doctor|port-listeners|file-locks --json` for diagnostics. Call prompt `agyrs-shell-guide` or read `skill://agyrs-shell/SKILL.md` for calling rules."
);

pub const EMBEDDED_SKILL_MD: &str = include_str!("../../../../skills/agyrs-shell/SKILL.md");

pub const SHELL_READ_ONLY_GUIDE_DESCRIPTION: &str =
    "Read-only rules for log_read, job_wait, job_list, and CLI diagnostics.";

pub const READ_ONLY_SHELL_GUIDE: &str = "\
# agyrs-shell (read-only mode)

Read-only inspection for active background jobs, retained logs, and Windows diagnostics.

## Tools
- `log_read`: Page retained output (`{\"log_id\":\"...\",\"stream\":\"stdout\",\"offset_bytes\":0,\"options\":{\"tail_bytes\":4096}}`). Supports `options.encoding` (`auto`, `utf-16le`, `gb18030`), `options.filter_regex`, `options.case_sensitive` (default `true`), `options.tail_lines`, `options.max_matches`, `options.verify_compact`, and `options.digest`. Follow `read_hint` (`offset_bytes` / `stderr_offset_bytes`).
- `job_wait`: Await exit, new output, or text/port readiness on an active job (`job_id`, `wait_ms`, `offset_bytes`, `stderr_offset_bytes`, `ready`, `wait_for_output`, `include_output`, `verify_compact`).
- `job_list`: List active background jobs (`active_total`).

## CLI Diagnostics
```bash
agyrs doctor --json
agyrs wsl-doctor --json
agyrs port-listeners <PORT> --check-excluded --json
agyrs file-locks \"<ABS_PATH>\" --json
```";

pub fn inspection_guide_description(filter: &ToolFilter) -> Cow<'static, str> {
    if filter.enabled_tools() == READ_ONLY_TOOLS {
        return Cow::Borrowed(SHELL_READ_ONLY_GUIDE_DESCRIPTION);
    }
    let names = filter.enabled_tools().join(", ");
    Cow::Owned(format!("Guide for {names} and CLI diagnostics."))
}

pub fn inspection_guide_body(filter: &ToolFilter) -> Cow<'static, str> {
    if filter.enabled_tools() == READ_ONLY_TOOLS {
        return Cow::Borrowed(READ_ONLY_SHELL_GUIDE);
    }
    let mut body = String::from("# agyrs-shell\n\n## Tools\n");
    if filter.is_enabled("job_kill") {
        body.push_str("- `job_kill`: Stop selected jobs.\n");
    }
    for line in READ_ONLY_SHELL_GUIDE
        .split_inclusive('\n')
        .skip_while(|line| !line.starts_with("- `"))
    {
        let tool = line
            .strip_prefix("- `")
            .and_then(|line| line.split_once("`: "));
        if tool.is_none_or(|(name, _)| filter.is_enabled(name)) {
            body.push_str(line);
        }
    }
    Cow::Owned(body)
}

/// Which MCP tools are reachable by the current caller so failure hints never point at hidden tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReachableExits {
    pub job_start: bool,
    pub job_wait: bool,
    pub job_kill: bool,
    pub log_read: bool,
}

impl ReachableExits {
    pub const fn all_mcp() -> Self {
        Self {
            job_start: true,
            job_wait: true,
            job_kill: true,
            log_read: true,
        }
    }

    pub const fn cli_only() -> Self {
        Self {
            job_start: false,
            job_wait: false,
            job_kill: false,
            log_read: false,
        }
    }

    pub const fn from_one_shot(one_shot: bool) -> Self {
        if one_shot {
            Self::cli_only()
        } else {
            Self::all_mcp()
        }
    }

    pub fn from_tool_filter(filter: &ToolFilter) -> Self {
        Self {
            job_start: filter.is_enabled("job_start"),
            job_wait: filter.is_enabled("job_wait"),
            job_kill: filter.is_enabled("job_kill"),
            log_read: filter.is_enabled("log_read"),
        }
    }
}

impl Default for ReachableExits {
    fn default() -> Self {
        Self::all_mcp()
    }
}

/// Produce handshake `instructions` aligned with the tools actually exposed by `filter`.
pub fn instructions_for(filter: &ToolFilter) -> Cow<'static, str> {
    if filter.enabled_tools() == TOOL_NAMES {
        return Cow::Borrowed(INSTRUCTIONS);
    }
    let can_exec = filter.can_execute();
    let mut workflow_clauses: Vec<String> = Vec::new();
    if filter.is_enabled("exec") {
        workflow_clauses.push("Chain dependent commands in exec".to_string());
    }
    if filter.is_enabled("exec_batch") {
        workflow_clauses.push("exec_batch for 2-16 independent commands".to_string());
    }
    let bg_tools: Vec<&str> = ["job_start", "job_wait", "job_list", "job_kill"]
        .into_iter()
        .filter(|name| filter.is_enabled(name))
        .collect();
    if !bg_tools.is_empty() {
        workflow_clauses.push(format!("{} for background tasks", bg_tools.join("/")));
    }
    if filter.is_enabled("log_read") {
        workflow_clauses.push("log_read for snapshots or paging".to_string());
    }

    let follow_clause = if filter.is_enabled("log_read") {
        "Follow hint and read_hint;"
    } else {
        "Follow hint;"
    };

    let mut lines = if can_exec {
        vec![
            "Windows native shell (Git Bash, PowerShell 7, Python, WSL 2) MCP server. Runs with full user permissions outside any sandbox.".to_string(),
            "Pass cwd for project commands. Use bash, pwsh or python on Windows drives, and wsl for Linux filesystems or explicit WSL tasks.".to_string(),
        ]
    } else if filter.is_enabled("job_kill") {
        vec!["Windows native shell (job management mode).".to_string()]
    } else {
        vec!["Windows native shell (read-only inspection mode).".to_string()]
    };
    if !workflow_clauses.is_empty() {
        let line = if filter.is_enabled("exec") {
            if workflow_clauses.len() == 1 {
                format!("{}.", workflow_clauses[0])
            } else {
                format!(
                    "{}; use {}.",
                    workflow_clauses[0],
                    workflow_clauses[1..].join(", ")
                )
            }
        } else {
            format!("Use {}.", workflow_clauses.join(", "))
        };
        lines.push(line);
    }
    if can_exec {
        lines.push(format!(
            "MSYS path conversion is off by default (use cygpath -m for native programs). {follow_clause} run CLI `agyrs doctor|wsl-doctor|port-listeners|file-locks --json` for diagnostics. Call prompt `agyrs-shell-guide` or read `skill://agyrs-shell/SKILL.md` for calling rules."
        ));
    } else {
        lines.push(format!(
            "{follow_clause} run CLI `agyrs doctor|wsl-doctor|port-listeners|file-locks --json` for diagnostics. Call prompt `agyrs-shell-guide` for rules."
        ));
    }
    Cow::Owned(lines.join("\n"))
}

/// Runtime filter controlling which MCP tools are exposed and which are marked eager (`alwaysLoad`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolFilter {
    enabled: Vec<&'static str>,
    eager: Vec<&'static str>,
}

impl Default for ToolFilter {
    fn default() -> Self {
        Self {
            enabled: TOOL_NAMES.to_vec(),
            eager: EAGER_TOOLS.to_vec(),
        }
    }
}

fn canonical_tool_name(raw: &str) -> Option<&'static str> {
    TOOL_NAMES.iter().copied().find(|&name| name == raw)
}

impl ToolFilter {
    /// Parse optional `--tools` and `--eager-tools` comma-separated tool lists.
    ///
    /// - `tools = None` enables all seven tools in canonical order.
    /// - `eager_tools = None` marks enabled tools in [`EAGER_TOOLS`] as eager.
    /// - `eager_tools = Some("none")` marks all enabled tools as lazy (on-demand).
    pub fn parse(tools: Option<&str>, eager_tools: Option<&str>) -> Result<Self, String> {
        Self::parse_with_read_only(tools, eager_tools, false)
    }

    /// Parse optional `--tools`, `--eager-tools`, and `--read-only` (keeps only [`READ_ONLY_TOOLS`]).
    pub fn parse_with_read_only(
        tools: Option<&str>,
        eager_tools: Option<&str>,
        read_only: bool,
    ) -> Result<Self, String> {
        let mut enabled: Vec<&'static str> = match tools {
            None => TOOL_NAMES.to_vec(),
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(format!(
                        "--tools requires at least one valid tool name. Valid tools: {}",
                        TOOL_NAMES.join(", ")
                    ));
                }
                let mut requested: Vec<&'static str> = Vec::new();
                for part in trimmed.split(',') {
                    let token = part.trim();
                    if token.is_empty() {
                        return Err(format!(
                            "Empty tool entry in --tools `{raw}`. Valid tools: {}",
                            TOOL_NAMES.join(", ")
                        ));
                    }
                    let Some(canon) = canonical_tool_name(token) else {
                        return Err(format!(
                            "Unknown tool `{token}` in --tools. Valid tools: {}",
                            TOOL_NAMES.join(", ")
                        ));
                    };
                    if !requested.contains(&canon) {
                        requested.push(canon);
                    }
                }
                TOOL_NAMES
                    .iter()
                    .copied()
                    .filter(|name| requested.contains(name))
                    .collect()
            }
        };

        if read_only {
            enabled.retain(|name| READ_ONLY_TOOLS.contains(name));
            if enabled.is_empty() {
                return Err(format!(
                    "--read-only left no enabled tools after filtering --tools. Read-only tools: {}",
                    READ_ONLY_TOOLS.join(", ")
                ));
            }
        }

        let eager: Vec<&'static str> = match eager_tools {
            None => EAGER_TOOLS
                .iter()
                .copied()
                .filter(|name| enabled.contains(name))
                .collect(),
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(
                        "--eager-tools requires at least one enabled tool name or `none`."
                            .to_string(),
                    );
                }
                if trimmed.eq_ignore_ascii_case("none") {
                    Vec::new()
                } else {
                    let mut requested: Vec<&'static str> = Vec::new();
                    for part in trimmed.split(',') {
                        let token = part.trim();
                        if token.is_empty() {
                            return Err(format!(
                                "Empty tool entry in --eager-tools `{raw}`. Valid tools: {} (or `none`)",
                                TOOL_NAMES.join(", ")
                            ));
                        }
                        let Some(canon) = canonical_tool_name(token) else {
                            return Err(format!(
                                "Unknown tool `{token}` in --eager-tools. Valid tools: {} (or `none`)",
                                TOOL_NAMES.join(", ")
                            ));
                        };
                        if !enabled.contains(&canon) {
                            return Err(format!(
                                "Tool `{canon}` in --eager-tools is not enabled by --tools ({})",
                                enabled.join(", ")
                            ));
                        }
                        if !requested.contains(&canon) {
                            requested.push(canon);
                        }
                    }
                    TOOL_NAMES
                        .iter()
                        .copied()
                        .filter(|name| requested.contains(name))
                        .collect()
                }
            }
        };

        Ok(Self { enabled, eager })
    }

    /// Select shell entries from an enclosing application registry; an empty subset is valid.
    pub fn select(enabled: impl Fn(&str) -> bool, eager: impl Fn(&str) -> bool) -> Self {
        let enabled: Vec<_> = TOOL_NAMES
            .into_iter()
            .filter(|name| enabled(name))
            .collect();
        let eager = enabled.iter().copied().filter(|name| eager(name)).collect();
        Self { enabled, eager }
    }

    pub fn is_enabled(&self, name: &str) -> bool {
        self.enabled.contains(&name)
    }

    pub fn can_execute(&self) -> bool {
        self.is_enabled("exec") || self.is_enabled("exec_batch") || self.is_enabled("job_start")
    }

    pub fn is_eager(&self, name: &str) -> bool {
        self.eager.contains(&name)
    }

    pub fn enabled_tools(&self) -> &[&'static str] {
        &self.enabled
    }

    pub fn eager_tools(&self) -> &[&'static str] {
        &self.eager
    }

    pub fn is_default(&self) -> bool {
        self.enabled.as_slice() == TOOL_NAMES && self.eager.as_slice() == EAGER_TOOLS
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    pub read_only_hint: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    pub idempotent_hint: bool,
    pub open_world_hint: bool,
}

pub const READ_ONLY_ANNOTATIONS: ToolAnnotations = ToolAnnotations {
    read_only_hint: true,
    destructive_hint: Some(false),
    idempotent_hint: true,
    open_world_hint: false,
};

pub const MUTATING_ANNOTATIONS: ToolAnnotations = ToolAnnotations {
    read_only_hint: false,
    destructive_hint: Some(true),
    idempotent_hint: false,
    open_world_hint: false,
};

pub const MUTATING_OPEN_WORLD_ANNOTATIONS: ToolAnnotations = ToolAnnotations {
    read_only_hint: false,
    destructive_hint: Some(true),
    idempotent_hint: false,
    open_world_hint: true,
};

/// Strip leading YAML frontmatter (`---` ... `---`), supporting both LF and CRLF line endings.
pub fn strip_frontmatter(raw: &str) -> &str {
    let trimmed = raw.trim_start();
    let Some(after_open) = trimmed
        .strip_prefix("---\r\n")
        .or_else(|| trimmed.strip_prefix("---\n"))
    else {
        return trimmed.trim();
    };
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return after_open[offset + line.len()..].trim();
        }
        offset += line.len();
    }
    trimmed.trim()
}

/// Strip YAML frontmatter from the embedded SKILL.md for `prompts/get` (`agyrs-shell-guide`).
pub fn shell_guide_body() -> &'static str {
    strip_frontmatter(EMBEDDED_SKILL_MD)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_frontmatter_for_shell_guide() {
        let body = shell_guide_body();
        assert!(body.starts_with("# agyrs-shell"));
        assert!(!body.contains("\nname: agyrs-shell"));

        let crlf_sample =
            "---\r\nname: agyrs-shell\r\ndescription: demo\r\n---\r\n\r\n# agyrs-shell\r\nbody\r\n";
        assert_eq!(strip_frontmatter(crlf_sample), "# agyrs-shell\r\nbody");
    }

    #[test]
    fn eager_set_matches_contract() {
        let default = ToolFilter::default();
        assert!(default.is_eager("exec"));
        assert!(default.is_eager("exec_batch"));
        assert!(default.is_eager("log_read"));
        assert!(!default.is_eager("job_start"));
        assert_eq!(TOOL_NAMES.len(), 7);
    }

    #[test]
    fn tool_filter_parses_subsets_eager_none_and_rejects_invalid() {
        let default = ToolFilter::parse(None, None).unwrap();
        assert!(default.is_default());
        assert_eq!(default.enabled_tools(), TOOL_NAMES);
        assert_eq!(default.eager_tools(), EAGER_TOOLS);

        for diagnostic in ["doctor", "wsl_doctor", "port_listeners", "file_locks"] {
            assert!(ToolFilter::parse(Some(diagnostic), None).is_err());
        }

        let subset_default_eager = ToolFilter::parse(Some("exec,job_wait"), None).unwrap();
        assert_eq!(subset_default_eager.enabled_tools(), &["exec", "job_wait"]);
        assert_eq!(subset_default_eager.eager_tools(), &["exec"]);

        let custom_eager =
            ToolFilter::parse(Some("exec,job_wait"), Some("job_wait,job_wait")).unwrap();
        assert_eq!(custom_eager.eager_tools(), &["job_wait"]);

        // Invalid inputs: empty, whitespace, case mismatch, retired tool, empty segments, disabled eager
        assert!(ToolFilter::parse(Some(""), None).is_err());
        assert!(ToolFilter::parse(Some("   "), None).is_err());
        assert!(ToolFilter::parse(Some("EXEC"), None).is_err());
        assert!(ToolFilter::parse(Some("exec,,log_read"), None).is_err());
        assert!(ToolFilter::parse(Some("exec,"), None).is_err());
        assert!(ToolFilter::parse(Some("request_status"), None).is_err());
        assert!(ToolFilter::parse(Some("doctor"), Some("exec")).is_err());
        assert!(ToolFilter::parse(None, Some("")).is_err());
        assert!(ToolFilter::parse(None, Some("exec,")).is_err());

        // --read-only filtering keeps only read-only tools and intersects with --tools.
        let ro_all = ToolFilter::parse_with_read_only(None, None, true).unwrap();
        assert_eq!(ro_all.enabled_tools(), READ_ONLY_TOOLS);
        assert_eq!(ro_all.eager_tools(), &["log_read"]);
        assert!(!ro_all.is_enabled("exec"));
        assert!(!ro_all.is_enabled("job_kill"));

        let ro_sub =
            ToolFilter::parse_with_read_only(Some("exec,job_wait,log_read"), None, true).unwrap();
        assert_eq!(ro_sub.enabled_tools(), &["log_read", "job_wait"]);
        assert_eq!(ro_sub.eager_tools(), &["log_read"]);

        assert!(ToolFilter::parse_with_read_only(Some("exec,job_kill"), None, true).is_err());
        assert!(ToolFilter::parse_with_read_only(None, Some("exec"), true).is_err());
    }

    #[test]
    fn reachable_exits_and_instructions_track_tool_filter_subsets() {
        let default = ToolFilter::default();
        assert_eq!(
            ReachableExits::from_tool_filter(&default),
            ReachableExits::all_mcp()
        );
        assert_eq!(instructions_for(&default).as_ref(), INSTRUCTIONS);

        // Plugin default profile omits all 4 diagnostic MCP tools -> routes to CLI subcommands.
        let plugin_default = ToolFilter::parse(
            Some("exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill"),
            Some("exec"),
        )
        .unwrap();
        let exits = ReachableExits::from_tool_filter(&plugin_default);
        assert!(exits.job_start);
        assert!(exits.job_wait);
        let text = instructions_for(&plugin_default);
        assert!(text.contains("agyrs doctor|wsl-doctor|port-listeners|file-locks --json"));
        assert!(!text.contains("use doctor, wsl_doctor"));

        let partial = ToolFilter::parse(Some("exec"), Some("exec")).unwrap();
        let partial_text = instructions_for(&partial);
        assert!(partial_text.contains("agyrs doctor|wsl-doctor|port-listeners|file-locks --json"));
        assert!(!partial_text.contains("exec_batch"));
        assert!(!partial_text.contains("job_start"));
        assert!(!partial_text.contains("log_read"));

        // --read-only keeps read-only job/log tools and must not advertise hidden mutating tools.
        let ro = ToolFilter::parse_with_read_only(None, None, true).unwrap();
        let ro_exits = ReachableExits::from_tool_filter(&ro);
        assert!(ro_exits.log_read && ro_exits.job_wait);
        assert!(!ro_exits.job_start && !ro_exits.job_kill);
        let ro_text = instructions_for(&ro);
        assert!(ro_text.contains("agyrs doctor|wsl-doctor|port-listeners|file-locks --json"));
        assert!(ro_text.contains("job_wait/job_list"));
        assert!(!ro_text.contains("in exec"));
        assert!(!ro_text.contains("exec_batch"));
        assert!(!ro_text.contains("job_start"));
        assert!(!ro_text.contains("job_kill"));
        assert!(!ro_text.contains("bash, pwsh"));
        assert!(ro_text.contains("read-only inspection mode"));
        assert!(!READ_ONLY_SHELL_GUIDE.contains("exec"));
        assert!(!READ_ONLY_SHELL_GUIDE.contains("job_start"));
        assert!(!READ_ONLY_SHELL_GUIDE.contains("job_kill"));
    }
}

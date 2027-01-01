//! Canonical MCP tool catalog, runtime tool filter, annotations and guidance text.

use serde::Serialize;
use std::borrow::Cow;

mod input_schemas;

/// Shell metadata in tools/list order. The unified host chooses its own enabled and eager sets.
pub struct ShellToolSpec {
    pub name: &'static str,
    pub annotations: ToolAnnotations,
    pub default_eager: bool,
    pub(super) title: &'static str,
    pub(super) description: &'static str,
    pub(super) input_schema: fn() -> serde_json::Value,
}

pub const SHELL_TOOL_SPECS: &[ShellToolSpec] = &[
    ShellToolSpec {
        name: "exec",
        annotations: MUTATING_OPEN_WORLD_ANNOTATIONS,
        default_eager: true,
        title: "Run foreground command",
        description: "Run command or program + args. Use job_wait/log_read after handoff.",
        input_schema: input_schemas::exec,
    },
    ShellToolSpec {
        name: "exec_batch",
        annotations: MUTATING_OPEN_WORLD_ANNOTATIONS,
        default_eager: true,
        title: "Run batch commands",
        description: "Supply 1-16 independent commands (up to 8 concurrent) or result_cursor alone. Failures set ok=false with failure_summary.",
        input_schema: input_schemas::exec_batch,
    },
    ShellToolSpec {
        name: "job_start",
        annotations: MUTATING_OPEN_WORLD_ANNOTATIONS,
        default_eager: false,
        title: "Start background job",
        description: "Start a background job returning job_id, with optional job-owned port readiness wait.",
        input_schema: input_schemas::job_start,
    },
    ShellToolSpec {
        name: "log_read",
        annotations: READ_ONLY_ANNOTATIONS,
        default_eager: true,
        title: "Read log",
        description: "Read a snapshot, byte page, tail, or regex matches by job_id or log_id.",
        input_schema: input_schemas::log_read,
    },
    ShellToolSpec {
        name: "job_wait",
        annotations: READ_ONLY_ANNOTATIONS,
        default_eager: false,
        title: "Wait for job",
        description: "Wait for exit, unread output, or readiness (use log_read for snapshots and paging).",
        input_schema: input_schemas::job_wait,
    },
    ShellToolSpec {
        name: "job_list",
        annotations: READ_ONLY_ANNOTATIONS,
        default_eager: false,
        title: "List jobs",
        description: "List session jobs and active counts.",
        input_schema: input_schemas::job_list,
    },
    ShellToolSpec {
        name: "job_kill",
        annotations: MUTATING_ANNOTATIONS,
        default_eager: false,
        title: "Stop job tree",
        description: "Stop a job process tree (graceful_ms tries soft stop; discard frees metadata and logs). After argument validation, the server checks cancellation and dispatches the stop. Later cancellation ends only response waiting and does not cancel the stop.",
        input_schema: input_schemas::job_kill,
    },
];

// Preserve the public fixed-size arrays and their catalog order for existing callers.
enum ToolSet {
    All,
    Eager,
    ReadOnly,
}

const fn tool_names<const N: usize>(set: ToolSet) -> [&'static str; N] {
    let mut names = [""; N];
    let mut index = 0;
    let mut count = 0;
    while index < SHELL_TOOL_SPECS.len() {
        let spec = &SHELL_TOOL_SPECS[index];
        let include = match set {
            ToolSet::All => true,
            ToolSet::Eager => spec.default_eager,
            ToolSet::ReadOnly => spec.annotations.read_only_hint,
        };
        if include {
            names[count] = spec.name;
            count += 1;
        }
        index += 1;
    }
    assert!(count == N);
    names
}

pub const TOOL_NAMES: [&str; SHELL_TOOL_SPECS.len()] = tool_names(ToolSet::All);
pub const EAGER_TOOLS: [&str; 3] = tool_names(ToolSet::Eager);
pub const READ_ONLY_TOOLS: [&str; 3] = tool_names(ToolSet::ReadOnly);

pub const EMBEDDED_SKILL_MD: &str = include_str!("../../../../skills/agyrs-edit-shell/SKILL.md");

pub const SHELL_READ_ONLY_GUIDE_DESCRIPTION: &str =
    "Read-only rules for log_read, job_wait, job_list, and CLI diagnostics.";

pub const READ_ONLY_SHELL_GUIDE: &str = "\
# agyrs-edit-shell (read-only mode)

Read-only inspection for session jobs, retained logs, and Windows diagnostics.

## Tools
- `log_read`: Page retained output (`{\"log_id\":\"...\",\"stream\":\"stdout\",\"offset_bytes\":0,\"options\":{\"tail_bytes\":4096}}`). Supports `options.encoding` (`auto`, `utf-16le`, `gb18030`), `options.filter_regex`, `options.case_sensitive` (default `true`), `options.tail_lines`, `options.max_matches`, `options.verify_compact`, and `options.digest`. Follow `cursor` (`cursor.tool` + `cursor.arguments`) or `read_hint` (`offset_bytes` / `stderr_offset_bytes`).
- `job_wait`: Await exit, unread output, or job-owned port readiness (`job_id`, `wait_ms`, `ready`, `verify_compact`). With `wait_for_output`, supply `offset_bytes` and/or `stderr_offset_bytes` to resume. Each omitted offset starts at that stream's current end. `include_output` defaults to true except for `ready` without offsets, which includes a diagnostic tail on exit or timeout. `status_known:false` means the job outcome is unknown.
- `job_list`: List session jobs including finished ones. Use `status:\"running\"` for running jobs. Counts ignore filters. `running_background` counts controlled background jobs still running. `active_total` also covers foreground handoffs, jobs with live descendants, and retained control handles.

## CLI Diagnostics
```bash
agyrs doctor --json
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
    let mut body = String::from("# agyrs-edit-shell\n\n## Tools\n");
    if filter.is_enabled("job_kill") {
        body.push_str("- `job_kill`: Stop selected jobs. After validation, the server checks cancellation and dispatches the stop. Later cancellation ends only response waiting.\n");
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
    pub job_list: bool,
    pub job_kill: bool,
    pub log_read: bool,
}

impl ReachableExits {
    pub const fn all_mcp() -> Self {
        Self {
            job_start: true,
            job_wait: true,
            job_list: true,
            job_kill: true,
            log_read: true,
        }
    }

    pub const fn cli_only() -> Self {
        Self {
            job_start: false,
            job_wait: false,
            job_list: false,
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
            job_list: filter.is_enabled("job_list"),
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
    /// - `tools = None` enables all shell tools in canonical order.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_frontmatter_for_shell_guide() {
        let body = strip_frontmatter(EMBEDDED_SKILL_MD);
        assert!(body.starts_with("# agyrs-edit-shell"));
        assert!(!body.contains("\nname: agyrs-edit-shell"));

        let crlf_sample = "---\r\nname: agyrs-edit-shell\r\ndescription: demo\r\n---\r\n\r\n# agyrs-edit-shell\r\nbody\r\n";
        assert_eq!(strip_frontmatter(crlf_sample), "# agyrs-edit-shell\r\nbody");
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

        for diagnostic in ["doctor", "port_listeners", "file_locks"] {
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
    fn reachable_exits_track_tool_filter_subsets() {
        let default = ToolFilter::default();
        assert_eq!(
            ReachableExits::from_tool_filter(&default),
            ReachableExits::all_mcp()
        );

        let plugin_default = ToolFilter::parse(
            Some("exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill"),
            Some("exec"),
        )
        .unwrap();
        let exits = ReachableExits::from_tool_filter(&plugin_default);
        assert!(exits.job_start);
        assert!(exits.job_wait);

        let ro = ToolFilter::parse_with_read_only(None, None, true).unwrap();
        let ro_exits = ReachableExits::from_tool_filter(&ro);
        assert!(ro_exits.log_read && ro_exits.job_wait);
        assert!(!ro_exits.job_start && !ro_exits.job_kill);
        assert!(!READ_ONLY_SHELL_GUIDE.contains("exec"));
        assert!(!READ_ONLY_SHELL_GUIDE.contains("job_start"));
        assert!(!READ_ONLY_SHELL_GUIDE.contains("job_kill"));
        assert!(READ_ONLY_SHELL_GUIDE.contains("status:\"running\""));
        assert!(READ_ONLY_SHELL_GUIDE.contains("running_background"));
    }
}

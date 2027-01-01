//! Profile selection, dispatch ownership and CLI/schema metadata for one host.
use agyrs_core::limits::{HostKind, HostProfile};
use agyrs_mcp::cli::CliOutcome;
use agyrs_mcp::protocol::CodeTools;
use agyrs_mcp::tools::{ANALYZE_ACTIONS, IPC_ONLY_CODE_TOOL_SPECS, TOOL_SPECS, ToolSpec};
use agyrs_shell::shared::schemas::tool_definition_for;
use agyrs_shell::shared::tools::{SHELL_TOOL_SPECS, TOOL_NAMES, ToolFilter};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Profile {
    #[default]
    All,
    Code,
    CodeVerify,
    Shell,
}

impl Profile {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "all" => Ok(Self::All),
            "code" => Ok(Self::Code),
            "code+verify" => Ok(Self::CodeVerify),
            "shell" => Ok(Self::Shell),
            _ => Err(format!(
                "Unknown --profile '{value}'. Expected all, code, code+verify or shell."
            )),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Engine {
    Code(&'static ToolSpec),
    Shell,
}

const MCP_TOOL_PREFIX: &str = "agyrs_agyrs_";

pub const DEFAULT_UNIFIED_SHELL_TOOLS: &[&str] = &["exec", "exec_batch", "log_read"];

const CLI_DIAGNOSTICS: &[(&str, &str, &str)] = &[
    ("doctor", "doctor", " --json"),
    ("port_listeners", "port-listeners", " <PORT> --json"),
    ("file_locks", "file-locks", " <PATH> --json"),
];

fn retired_tool_hint(name: &str) -> Option<String> {
    if let Some(bare) = name.strip_prefix("mcp__agyrs__") {
        let mut hint = "The 'mcp__agyrs__' prefix is retired. Use bare tool names.".to_owned();
        if let Some(entry) = catalog().find(|entry| entry.name == bare) {
            hint.push_str(&format!(" Inspect with '{}'.", entry.schema_command()));
        }
        return Some(hint);
    }
    match name {
        "job_write" => {
            Some("Tool 'job_write' is retired. Send one-shot stdin with job_start or exec instead.")
        }
        "repo_map" => Some(
            "Tool 'repo_map' is retired. Use analyze with action 'task_context' or 'dep_graph', or use quick_outline.",
        ),
        _ => None,
    }
    .map(str::to_owned)
}

pub(crate) fn moved_tool_hint(name: &str, help: bool) -> Option<String> {
    if let Some(hint) = retired_tool_hint(name) {
        return Some(if help {
            hint
        } else {
            format!("MCP error -32602: {hint}")
        });
    }
    let (canonical, cli, example) =
        if let Some(&entry) = CLI_DIAGNOSTICS.iter().find(|&&(tool, _, _)| tool == name) {
            entry
        } else {
            let spec = IPC_ONLY_CODE_TOOL_SPECS
                .iter()
                .find(|spec| spec.name == name || spec.cli_subcommand == name);
            let canonical = spec.map_or(name, |spec| spec.name);
            if canonical != "lsp_status" && !ANALYZE_ACTIONS.contains(&canonical) {
                return None;
            }
            let cli = spec.map_or("analyze", |spec| spec.cli_subcommand);
            let args = match canonical {
                "diff_impact" | "affected_tests" => " --base HEAD",
                "dep_graph" => " <PATHS...> --direction both",
                "symbol_refs" => " <SYMBOL>",
                "pack_context" | "diagnostics" => " <PATHS...>",
                "semantic_refs" => " --symbol <NAME> [--scope <PATH>]",
                "patch_impact" => " --patch <TEXT>",
                "lsp_status" => " status",
                _ => "",
            };
            (canonical, cli, args)
        };
    let command = if cli == "analyze" {
        format!("agyrs analyze {canonical}")
    } else {
        format!("agyrs {cli}")
    };
    let mut msg = if help {
        format!("Tool '{name}' moved to CLI: run '{command} --help'")
    } else {
        format!(
            "MCP error -32602: Tool '{canonical}' not found; moved to CLI: run '{command}{example}'"
        )
    };
    if !help {
        match canonical {
            "diff_impact" => msg.push_str(" (or '--base main...WORKTREE')"),
            "affected_tests" => msg.push_str(" (or '<PATHS...>')"),
            _ => {}
        }
    }
    if ANALYZE_ACTIONS.contains(&canonical) {
        msg.push_str(&format!(" (or MCP `analyze` with action '{canonical}')"));
    }
    msg.push('.');
    Some(msg)
}

pub(crate) fn strip_tool_prefix(raw: &str) -> &str {
    raw.strip_prefix(MCP_TOOL_PREFIX).unwrap_or(raw)
}

#[derive(Clone, Copy)]
pub struct Entry {
    pub name: &'static str,
    pub cli: Option<&'static str>,
    pub engine: Engine,
    read_only: bool,
    default_enabled: bool,
    default_eager: bool,
}

impl Entry {
    fn schema_command(self) -> String {
        let profile = if self.default_enabled {
            ""
        } else {
            "--profile shell "
        };
        format!("agyrs schema {profile}{}", self.name)
    }

    fn definition(
        self,
        eager: bool,
        host: HostProfile,
        shell: &ToolFilter,
        reuse: Option<&CodeTools>,
        has_analyze: bool,
    ) -> Value {
        let mut value = match self.engine {
            Engine::Code(spec) => reuse
                .and_then(|code| code.tool_definition(self.name))
                .cloned()
                .unwrap_or_else(|| {
                    spec.build_definition_with_capabilities(
                        host.inline_max_bytes,
                        shell.can_execute(),
                        shell.is_enabled("job_wait"),
                    )
                }),
            Engine::Shell => {
                tool_definition_for(self.name, shell).expect("shell catalog entry has a schema")
            }
        };
        if has_analyze {
            agyrs_mcp::tools::apply_analyze_guidance(&mut value, host.kind);
        }
        agyrs_mcp::protocol::apply_tool_metadata(&mut value, eager, host);
        value
    }

    fn admitted(self, profile: Profile) -> bool {
        match self.engine {
            Engine::Code(_) if self.name == "verify_delta" => {
                matches!(profile, Profile::All | Profile::CodeVerify)
            }
            Engine::Code(_) => profile != Profile::Shell,
            Engine::Shell => matches!(profile, Profile::All | Profile::Shell),
        }
    }
}

fn catalog() -> impl Iterator<Item = Entry> {
    let code = TOOL_SPECS.iter().map(|spec| Entry {
        name: spec.name,
        cli: Some(spec.cli_subcommand),
        engine: Engine::Code(spec),
        read_only: spec.read_only,
        default_enabled: true,
        default_eager: spec.default_eager,
    });
    let shell = SHELL_TOOL_SPECS.iter().map(|spec| Entry {
        name: spec.name,
        cli: (spec.name == "exec").then_some(spec.name),
        engine: Engine::Shell,
        read_only: spec.annotations.read_only_hint,
        default_enabled: DEFAULT_UNIFIED_SHELL_TOOLS.contains(&spec.name),
        default_eager: spec.name == "exec",
    });
    code.chain(shell)
}

fn selection(flag: &str, csv: &str) -> Result<HashSet<String>, String> {
    csv.split(',')
        .map(|part| {
            let name = part.trim();
            catalog()
                .find(|entry| entry.name == name)
                .map(|entry| entry.name.to_owned())
                .ok_or_else(|| {
                    let normalized = strip_tool_prefix(name).replace('-', "_");
                    if let Some(hint) = retired_tool_hint(&normalized) {
                        return format!("{hint} Remove '{name}' from {flag}.");
                    }
                    format!(
                        "Unknown or empty tool '{name}' in {flag}. Valid tools: {}",
                        Registry::all_tool_names().join(", ")
                    )
                })
        })
        .collect()
}

pub struct Registry {
    enabled: Vec<Entry>,
    eager: HashSet<String>,
}

impl Registry {
    pub fn select(
        profile: Profile,
        tools: Option<&str>,
        eager: Option<&str>,
        read_only: bool,
    ) -> Result<Self, String> {
        let filter = tools.map(|csv| selection("--tools", csv)).transpose()?;
        let enabled: Vec<_> = catalog()
            .filter(|entry| {
                entry.admitted(profile)
                    && (!read_only || entry.read_only)
                    && match filter.as_ref() {
                        Some(names) => names.contains(entry.name),
                        None => profile != Profile::All || entry.default_enabled,
                    }
            })
            .collect();
        if enabled.is_empty() {
            return Err(
                "No enabled tools after applying --tools, --profile and --read-only.".into(),
            );
        }
        let eager = match eager {
            Some(raw) if raw.trim().eq_ignore_ascii_case("none") => HashSet::new(),
            Some(raw) => {
                let names = selection("--eager-tools", raw)?;
                if let Some(name) = names
                    .iter()
                    .find(|name| !enabled.iter().any(|entry| entry.name == name.as_str()))
                {
                    return Err(format!("Tool '{name}' in --eager-tools is not enabled."));
                }
                names
            }
            None => enabled
                .iter()
                .filter(|e| e.default_eager)
                .map(|e| e.name.to_owned())
                .collect(),
        };
        Ok(Self { enabled, eager })
    }

    pub fn find(&self, raw: &str) -> Option<Entry> {
        let name = strip_tool_prefix(raw);
        self.enabled
            .iter()
            .copied()
            .find(|entry| entry.name == name)
    }

    pub fn is_shell_name(raw: &str) -> bool {
        TOOL_NAMES.contains(&strip_tool_prefix(raw))
    }

    /// Route disabled and migrated tools through the shell's bounded error renderer.
    /// This mapping must never extend the enabled catalog.
    pub(crate) fn shell_response_name(raw: &str) -> Option<&str> {
        let bare = strip_tool_prefix(raw);
        if Self::is_shell_name(raw) {
            return Some(bare);
        }
        if matches!(bare, "job_write" | "job-write") {
            return Some("job_write");
        }
        CLI_DIAGNOSTICS
            .iter()
            .find_map(|&(tool, cli, _)| (bare == tool || bare == cli).then_some(tool))
    }

    pub fn cli_entry(name: &str) -> Option<Entry> {
        let canonical = if name == "run" { "exec" } else { name };
        catalog().find(|entry| {
            entry.cli == Some(canonical) || entry.cli.is_some() && entry.name == canonical
        })
    }

    pub fn can_execute(&self) -> bool {
        self.shell_filter().can_execute()
    }

    pub fn can_edit(&self) -> bool {
        self.enabled
            .iter()
            .any(|entry| matches!(entry.engine, Engine::Code(_)) && !entry.read_only)
    }

    pub fn has_code(&self) -> bool {
        self.enabled
            .iter()
            .any(|entry| matches!(entry.engine, Engine::Code(_)))
    }

    pub fn has_shell(&self) -> bool {
        self.enabled
            .iter()
            .any(|entry| matches!(entry.engine, Engine::Shell))
    }

    pub fn code_names(&self) -> HashSet<String> {
        self.enabled
            .iter()
            .filter(|e| matches!(e.engine, Engine::Code(_)))
            .map(|e| e.name.to_owned())
            .collect()
    }

    pub fn shell_filter(&self) -> ToolFilter {
        ToolFilter::select(
            |name| self.find(name).is_some(),
            |name| self.eager.contains(name),
        )
    }

    pub fn all_tool_names() -> Vec<&'static str> {
        catalog().map(|entry| entry.name).collect()
    }

    pub fn tool_names(&self) -> Vec<&'static str> {
        self.enabled.iter().map(|entry| entry.name).collect()
    }

    fn build_definitions(&self, code: Option<&CodeTools>, host: HostProfile) -> Vec<Value> {
        let reuse =
            code.filter(|_| host.inline_max_bytes == HostProfile::resolve("").inline_max_bytes);
        let has_analyze = self.find("analyze").is_some();
        let shell = self.shell_filter();
        self.enabled
            .iter()
            .map(|entry| {
                entry.definition(
                    self.eager.contains(entry.name),
                    host,
                    &shell,
                    reuse,
                    has_analyze,
                )
            })
            .collect()
    }

    #[cfg(test)]
    pub fn definitions(&self) -> Vec<Value> {
        self.build_definitions(None, HostProfile::resolve(""))
    }

    pub fn definitions_reusing_code(&self, code: &CodeTools, host: HostProfile) -> Vec<Value> {
        self.build_definitions(Some(code), host)
    }

    /// Describe the complete compiled catalog, independent of this invocation's filters.
    fn manifest() -> Value {
        let defaults =
            |profile| Self::select(profile, None, None, false).expect("built-in profile has tools");
        let all = defaults(Profile::All);
        let code = defaults(Profile::Code);
        let shell = defaults(Profile::Shell);
        let tools = catalog()
            .map(|entry| {
                let engine = match entry.engine {
                    Engine::Code(_) => "code",
                    Engine::Shell => "shell",
                };
                json!({
                    "name": entry.name,
                    "engine": engine,
                    "cli_subcommand": entry.cli,
                    "read_only": entry.read_only,
                    "default_eager": entry.default_eager,
                })
            })
            .collect::<Vec<_>>();
        let eager = |registry: &Self| {
            registry
                .enabled
                .iter()
                .filter(|entry| registry.eager.contains(entry.name))
                .map(|entry| entry.name)
                .collect::<Vec<_>>()
        };
        let ipc_only: Vec<_> = IPC_ONLY_CODE_TOOL_SPECS.iter().map(|s| s.name).collect();
        let cli_only: Vec<_> = CLI_DIAGNOSTICS
            .iter()
            .map(|d| d.0)
            .chain(ipc_only.iter().copied())
            .collect();
        let empty = serde_json::Map::new();
        let root_tools: Vec<_> = agyrs_mcp::ipc::ipc_forwardable_tools()
            .iter()
            .copied()
            .filter(|name| agyrs_mcp::protocol::tool_needs_workspace_roots(name, &empty))
            .collect();
        let root_actions: Vec<_> = ANALYZE_ACTIONS
            .iter()
            .copied()
            .filter(|action| {
                let args = serde_json::Map::from_iter([("action".into(), json!(action))]);
                agyrs_mcp::protocol::tool_needs_workspace_roots("analyze", &args)
            })
            .collect();
        let file_writes: Vec<_> = TOOL_SPECS
            .iter()
            .map(|s| s.name)
            .filter(|name| agyrs_mcp::protocol::is_file_write_tool(name))
            .collect();
        json!({
            "schema_version": 2,
            "tree_sitter": agyrs_mcp::tools::tree_sitter_manifest(),
            "tools": tools,
            "profiles": {
                "all": all.tool_names(),
                "code": code.tool_names(),
                "code+verify": defaults(Profile::CodeVerify).tool_names(),
                "shell": shell.tool_names(),
            },
            "inline_max_bytes": {
                "generic": HostKind::Generic.inline_default(),
                "antigravity": HostKind::Antigravity.inline_default(),
            },
            "default_eager_tools": eager(&all),
            "code_eager_tools": eager(&code),
            "default_unified_shell_tools": DEFAULT_UNIFIED_SHELL_TOOLS,
            "cli_only_tools": cli_only,
            "ipc_only_code_tools": ipc_only,
            "ipc_forwardable_tools": agyrs_mcp::ipc::ipc_forwardable_tools(),
            "file_write_tools": file_writes,
            "read_only_denied_tools": catalog()
                .filter(|entry| !entry.read_only)
                .map(|entry| entry.name)
                .collect::<Vec<_>>(),
            "workspace_root_tools": root_tools,
            "workspace_root_actions": root_actions,
            "shell_eager_tools": eager(&shell),
            "analyze_actions": ANALYZE_ACTIONS.as_slice(),
        })
    }

    fn resolve_schema_target(
        &self,
        raw: &str,
        build: &impl Fn(&Entry) -> Value,
    ) -> Result<Value, CliOutcome> {
        let unprefixed = strip_tool_prefix(raw);
        let normalized = unprefixed.replace('-', "_");
        let matches_target =
            |e: &Entry| e.name == normalized || e.cli == Some(unprefixed) || e.cli == Some(raw);
        if let Some(entry) = self.enabled.iter().copied().find(matches_target) {
            return Ok(build(&entry));
        }
        let enabled_list = self.tool_names().join(", ");
        if let Some(hint) = moved_tool_hint(&normalized, true) {
            return Err(CliOutcome::usage_err(format!(
                "{hint} Enabled tools: {enabled_list}"
            )));
        }
        if let Some(disabled) = catalog().find(matches_target) {
            return Err(CliOutcome::usage_err(format!(
                "Tool '{}' is not enabled in the active profile/filter. Inspect with '{}'. Enabled tools: {enabled_list}",
                disabled.name,
                disabled.schema_command()
            )));
        }
        Err(CliOutcome::usage_err(format!(
            "Unknown tool or subcommand '{raw}'. Enabled tools: {enabled_list}"
        )))
    }

    #[cfg(test)]
    pub fn schema(&self, args: &[String]) -> CliOutcome {
        self.schema_with_skills(args, None, crate::guides::skill_bundle)
    }

    pub fn schema_with_skills(
        &self,
        args: &[String],
        schema_host: Option<HostKind>,
        render: fn(&Self, HostKind) -> Value,
    ) -> CliOutcome {
        let parsed = match parse_schema_args(args) {
            Ok(parsed) => parsed,
            Err(outcome) => return outcome,
        };
        let host = schema_host
            .map(HostProfile::for_plugin)
            .unwrap_or_else(|| HostProfile::resolve(""));
        let shell = self.shell_filter();
        let build = |e: &Entry| {
            let mut value = e.definition(
                self.eager.contains(e.name),
                host,
                &shell,
                None,
                self.find("analyze").is_some(),
            );
            if let Some(name) = e.cli {
                value["cli_subcommand"] = json!(name);
            }
            value
        };
        let value = match parsed.target {
            Some(raw) => match self.resolve_schema_target(raw, &build) {
                Ok(v) => v,
                Err(outcome) => return outcome,
            },
            None if parsed.manifest => Self::manifest(),
            None if parsed.skills => render(self, host.kind),
            None => json!({"tools": self.enabled.iter().map(build).collect::<Vec<_>>()}),
        };
        if parsed.pretty {
            CliOutcome::ok(serde_json::to_string_pretty(&value).expect("JSON serialization"))
        } else {
            CliOutcome::ok(value.to_string())
        }
    }
}

struct SchemaArgs<'a> {
    pretty: bool,
    skills: bool,
    manifest: bool,
    target: Option<&'a str>,
}

fn parse_schema_args(args: &[String]) -> Result<SchemaArgs<'_>, CliOutcome> {
    let mut pretty = false;
    let mut skills = false;
    let mut manifest = false;
    let mut target = None;
    let mut literal = false;
    for arg in args {
        if literal {
            if target.is_none() {
                target = Some(arg.as_str());
                continue;
            }
            return Err(CliOutcome::usage_err(format!(
                "Unexpected schema argument '{arg}'."
            )));
        }
        if arg == "--" {
            literal = true;
            continue;
        }
        let (flag, inline) = agyrs_mcp::cli::split_flag(arg);
        match flag {
            "--skills" if inline.is_none() => skills = true,
            "--manifest" if inline.is_none() => manifest = true,
            "--pretty" => match inline {
                None => pretty = true,
                Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" => pretty = true,
                    "false" | "0" => pretty = false,
                    _ => {
                        return Err(CliOutcome::usage_err(format!(
                            "Invalid --pretty value '{raw}'. Expected true or false."
                        )));
                    }
                },
            },
            "-h" | "--help" if inline.is_none() => {
                return Err(CliOutcome::ok(
                    agyrs_mcp::cli::subcommand_help_text("schema")
                        .unwrap_or("Usage: agyrs schema [TOOL | --skills | --manifest] [--pretty]"),
                ));
            }
            s if s.starts_with('-') => {
                return Err(CliOutcome::usage_err(format!(
                    "Unknown schema option '{arg}'."
                )));
            }
            s if target.is_none() => target = Some(s),
            s => {
                return Err(CliOutcome::usage_err(format!(
                    "Unexpected schema argument '{s}'."
                )));
            }
        }
    }
    if manifest && (skills || target.is_some()) {
        return Err(CliOutcome::usage_err(
            "Use schema --manifest without --skills or a tool name.",
        ));
    }
    if skills && target.is_some() {
        return Err(CliOutcome::usage_err(
            "Use schema --skills without a tool name.",
        ));
    }
    Ok(SchemaArgs {
        pretty,
        skills,
        manifest,
        target,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn combined_default_index_and_output_buffers_stay_bounded() {
        use agyrs_core::workspace::DEFAULT_MAX_ENGINE_BYTES;
        use agyrs_shell::jobs::RegistryLimits;
        use agyrs_shell::output::ChannelConfig;
        use agyrs_shell::shared::limits::{
            INLINE_VERIFY_CONCURRENCY, MAX_INLINE_VERIFY_STREAM_BYTES,
        };

        let limits = RegistryLimits::default();
        let channel = ChannelConfig::default();
        // Completed jobs and standalone log handles each have their own retention queue.
        // OutputChannel clones share storage; handing a live job or log to the registry
        // does not allocate another pair of buffers for that handle.
        let ordinary_handles = limits.max_active_processes + 2 * limits.max_retained_jobs;
        let bytes_per_handle = 2 * (channel.memory_cap + channel.tail_capacity);

        // Verification can run beside a full ordinary queue. It owns regular stdout/stderr
        // channels for paging, and a separate bounded head+tail preview per stream.
        let verify_bytes =
            INLINE_VERIFY_CONCURRENCY * (bytes_per_handle + 2 * MAX_INLINE_VERIFY_STREAM_BYTES);
        let total = DEFAULT_MAX_ENGINE_BYTES + ordinary_handles * bytes_per_handle + verify_bytes;
        const DEFAULT_MANAGED_BUFFER_CEILING: usize = 694 * 1024 * 1024 + 32 * 1024;
        assert!(
            total <= DEFAULT_MANAGED_BUFFER_CEILING,
            "managed index and output buffer capacities total {total} B (limit {DEFAULT_MANAGED_BUFFER_CEILING} B)"
        );
    }

    #[test]
    fn comparison_profile_never_grants_execution() {
        for read_only in [true, false] {
            let registry = Registry::select(
                Profile::parse("code+verify").expect("profile"),
                None,
                None,
                read_only,
            )
            .expect("selection");
            assert!(registry.find("verify_delta").is_some());
            assert!(!registry.can_execute());
            assert!(registry.shell_filter().enabled_tools().is_empty());
            for name in ["trace", "verify_delta"] {
                assert!(!registry.eager.contains(name));
            }
        }
        for profile in [Profile::Code, Profile::Shell] {
            assert!(Registry::select(profile, Some("verify_delta"), None, false).is_err());
        }
        assert!(
            Registry::select(
                Profile::CodeVerify,
                Some("exec,exec_batch,job_start"),
                None,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn unified_catalog_preserves_full_schemas_and_filters_aliases() {
        let defaults = Registry::select(Profile::All, None, None, false).expect("defaults");
        assert_eq!(defaults.enabled.len(), 15);
        assert_eq!(defaults.eager.len(), 4);
        for expected in [
            "batch_search",
            "apply_edits",
            "quick_outline",
            "read_slices",
            "checkpoint",
            "analyze",
            "rename_symbol",
            "inspect",
            "code_actions",
            "trace",
            "verify_delta",
            "changes",
            "exec",
            "exec_batch",
            "log_read",
        ] {
            assert!(defaults.find(expected).is_some(), "missing {expected}");
        }
        for omitted in ["job_start", "job_wait", "job_list", "job_kill", "job_write"] {
            assert!(
                defaults.find(omitted).is_none(),
                "default unified profile must omit {omitted}"
            );
        }
        assert_eq!(
            Registry::select(Profile::Shell, None, None, false)
                .expect("shell profile")
                .enabled
                .len(),
            TOOL_NAMES.len()
        );
        for kind in [HostKind::Generic, HostKind::Antigravity] {
            let host = HostProfile {
                kind,
                inline_max_bytes: kind.inline_default(),
            };
            let definitions = defaults.build_definitions(None, host);
            assert_eq!(definitions.len(), defaults.enabled.len());
            for (entry, schema) in defaults.enabled.iter().zip(definitions) {
                assert_eq!(schema["name"], entry.name);
                let eager = kind == HostKind::Generic && defaults.eager.contains(entry.name);
                assert_eq!(
                    schema["_meta"].get("anthropic/alwaysLoad"),
                    eager.then_some(&Value::Bool(true)),
                    "{kind:?} {}",
                    entry.name
                );
                let limit = host.inline_max_bytes;
                let mut original = match entry.engine {
                    Engine::Code(spec) => spec.build_definition_with_capabilities(
                        limit,
                        defaults.can_execute(),
                        false,
                    ),
                    Engine::Shell => tool_definition_for(entry.name, &defaults.shell_filter())
                        .expect("shell schema"),
                };
                if matches!(entry.name, "apply_edits" | "rename_symbol") {
                    assert!(
                        schema["inputSchema"]["properties"]
                            .get("verify_foreground_wait_ms")
                            .is_none()
                    );
                }
                agyrs_mcp::tools::apply_analyze_guidance(&mut original, kind);
                for field in ["inputSchema", "description", "annotations"] {
                    assert_eq!(
                        schema[field], original[field],
                        "{kind:?} {} {field}",
                        entry.name
                    );
                }
            }
        }
        let names = catalog().map(|e| e.name).collect::<Vec<_>>().join(",");
        assert_eq!(
            Registry::select(Profile::All, Some(&names), None, false)
                .expect("all")
                .enabled
                .len(),
            19
        );
        assert!(Registry::select(Profile::All, Some("job_write"), None, true).is_err());
        let job_wait_only =
            Registry::select(Profile::All, Some("job_wait"), None, false).expect("job_wait");
        assert_eq!(
            job_wait_only.find("job_wait").map(|e| e.name),
            Some("job_wait")
        );
        let subset = Registry::select(
            Profile::All,
            Some("apply_edits,log_read"),
            Some("none"),
            false,
        )
        .expect("subset");
        assert_eq!(
            subset.find("apply_edits").map(|e| e.name),
            Some("apply_edits")
        );
        assert_eq!(
            subset.find("agyrs_agyrs_apply_edits").map(|e| e.name),
            Some("apply_edits")
        );
        assert_eq!(subset.find("log_read").map(|e| e.name), Some("log_read"));
        assert_eq!(
            subset.find("agyrs_agyrs_log_read").map(|e| e.name),
            Some("log_read")
        );
        assert!(subset.find("agyrs_agyrs_exec").is_none());
        assert!(subset.find("agyrs_agyrs_batch_search").is_none());
        assert!(subset.find("agyrs_agyrs_doctor").is_none());
        assert!(Registry::is_shell_name("exec"));
        assert!(Registry::is_shell_name("agyrs_agyrs_exec"));
        assert!(!Registry::is_shell_name("agyrs_agyrs_doctor"));
        assert!(!Registry::is_shell_name("apply_edits"));
        assert!(!Registry::is_shell_name("agyrs_agyrs_apply_edits"));
        assert!(!Registry::is_shell_name("agyrs_agyrs_unknown"));
        assert!(!subset.can_execute());
        assert!(
            !Registry::select(Profile::Code, None, None, false)
                .expect("code")
                .can_execute()
        );
        assert!(
            !Registry::select(Profile::All, None, None, true)
                .expect("read only")
                .can_execute()
        );
    }

    #[test]
    fn eager_override_preserves_all_enabled_tools() {
        let all = Registry::all_tool_names();
        let names = all.join(",");
        let host = HostProfile {
            kind: HostKind::Generic,
            inline_max_bytes: HostKind::Generic.inline_default(),
        };
        for eager in [None, Some("quick_outline,exec"), Some("none")] {
            let registry = Registry::select(Profile::All, Some(&names), eager, false).unwrap();
            let tools = registry.build_definitions(None, host);
            assert_eq!(tools.len(), all.len());
            for (tool, &name) in tools.iter().zip(&all) {
                assert_eq!(tool["name"], name);
                let expected = match eager {
                    None => matches!(
                        name,
                        "batch_search" | "apply_edits" | "read_slices" | "exec"
                    ),
                    Some("none") => false,
                    Some(_) => matches!(name, "quick_outline" | "exec"),
                };
                assert_eq!(
                    tool["_meta"].get("anthropic/alwaysLoad"),
                    expected.then_some(&Value::Bool(true)),
                    "{eager:?} {name}"
                );
            }
        }
    }

    #[test]
    fn windows_plugin_template_matches_the_public_default_surface() {
        let template: Value =
            serde_json::from_str(include_str!("../../../plugin/mcp_config.template.json"))
                .expect("valid Windows plugin template");
        let servers = template["mcpServers"].as_object().expect("server map");
        assert_eq!(servers.len(), 1);
        let server = &servers["agyrs"];
        assert_eq!(server["command"], "__AGYRS_BIN__");
        let args = server["args"]
            .as_array()
            .expect("MCP args")
            .iter()
            .map(|v| v.as_str().expect("string flag").to_owned())
            .collect::<Vec<_>>();
        let options = crate::options::Options::parse(&args).expect("configured flags");
        let configured = Registry::select(
            options.profile,
            options.tools.as_deref(),
            options.eager.as_deref(),
            options.read_only,
        )
        .expect("configured registry");
        let defaults = Registry::select(Profile::All, None, None, false).expect("default registry");
        assert_eq!(configured.definitions(), defaults.definitions());
        assert!(server.get("tools").is_none());
        assert_eq!(configured.eager, defaults.eager);
    }

    #[test]
    fn unified_default_schema_byte_budgets_stay_bounded() {
        const MAX_UNIFIED_EAGER_SCHEMA_BYTES: usize = 14_000;

        let defaults = Registry::select(Profile::All, None, None, false).expect("defaults");
        for kind in [HostKind::Generic, HostKind::Antigravity] {
            let host = HostProfile {
                kind,
                inline_max_bytes: kind.inline_default(),
            };
            let eager_bytes: usize = defaults
                .build_definitions(None, host)
                .iter()
                .filter(|def| {
                    // Antigravity preloads from the plugin configuration instead of MCP flags.
                    if kind == HostKind::Antigravity {
                        defaults
                            .eager
                            .contains(def["name"].as_str().expect("tool name"))
                    } else {
                        def["_meta"]["anthropic/alwaysLoad"] == true
                    }
                })
                .map(|def| def.to_string().len())
                .sum();
            assert!(
                eager_bytes <= MAX_UNIFIED_EAGER_SCHEMA_BYTES,
                "{kind:?} eager schema grew to {eager_bytes} B (limit {MAX_UNIFIED_EAGER_SCHEMA_BYTES} B)"
            );
        }
    }

    #[test]
    fn schema_manifest_tracks_catalog_profiles_and_real_analyze_routes() {
        let defaults = Registry::select(Profile::All, None, None, false).expect("defaults");
        let filtered = Registry::select(Profile::Code, Some("inspect"), Some("none"), true)
            .expect("restricted registry");
        let manifest = defaults.schema(&["--manifest".into()]);
        assert_eq!(manifest.exit_code, 0, "{}", manifest.stderr);
        let data: Value = serde_json::from_str(&manifest.stdout).expect("manifest");
        let pretty = filtered.schema(&["--manifest".into(), "--pretty".into()]);
        assert_eq!(
            pretty.stdout,
            serde_json::to_string_pretty(&data).expect("pretty")
        );
        assert_eq!(data["schema_version"], 2);
        let grammars = &data["tree_sitter"];
        let available = grammars["available"].as_array().expect("grammar list");
        assert!(available.contains(&json!("powershell")));
        assert_eq!(grammars["profile"], "full");
        assert_eq!(available.len(), 19);
        assert_eq!(grammars["omitted"], json!([]));
        assert!(available.contains(&json!("c-sharp")));
        assert_eq!(data["profiles"]["all"], json!(defaults.tool_names()));
        assert_eq!(
            data["default_unified_shell_tools"],
            json!(DEFAULT_UNIFIED_SHELL_TOOLS)
        );
        assert!(!manifest.stdout.contains("codex"));
        let code_eager = ["batch_search", "apply_edits", "read_slices"];
        assert_eq!(data["code_eager_tools"], json!(code_eager));
        let mut unified_eager = code_eager.to_vec();
        unified_eager.push("exec");
        assert_eq!(data["default_eager_tools"], json!(unified_eager));
        assert_eq!(data["shell_eager_tools"], json!(["exec"]));
        let denied: Vec<_> = catalog()
            .filter(|entry| !entry.read_only)
            .map(|entry| entry.name)
            .collect();
        assert_eq!(data["read_only_denied_tools"], json!(denied));
        let entries = data["tools"].as_array().expect("catalog");
        assert_eq!(entries.len(), Registry::all_tool_names().len());
        let all_names = Registry::all_tool_names().join(",");
        let registry = Registry::select(Profile::All, Some(&all_names), None, false).expect("full");
        for (entry, tool) in entries.iter().zip(&registry.enabled) {
            assert_eq!(entry["name"], tool.name);
            assert_eq!(entry["read_only"], tool.read_only);
            assert_eq!(entry["default_eager"], registry.eager.contains(tool.name));
        }
        let schema = defaults.schema(&["analyze".into()]);
        let schema: Value = serde_json::from_str(&schema.stdout).expect("analyze schema");
        assert_eq!(
            data["analyze_actions"],
            schema["inputSchema"]["properties"]["action"]["enum"]
        );
        for action in ANALYZE_ACTIONS.iter() {
            let hint = format!("MCP `analyze` with action '{action}'");
            let moved = defaults.schema(&[(*action).into()]);
            assert_eq!(moved.exit_code, 2);
            assert!(moved.stderr.contains(&hint), "{}", moved.stderr);
            assert!(crate::session_helpers::format_unknown_tool_error(action).contains(&hint));
        }
        for invalid in ["inspect", "--skills", "--manifest=true"] {
            assert_eq!(
                defaults
                    .schema(&["--manifest".into(), invalid.into()])
                    .exit_code,
                2
            );
        }
    }

    #[test]
    fn schema_help_reuses_full_subcommand_help_with_examples() {
        let defaults = Registry::select(Profile::All, None, None, false).expect("defaults");
        let expected =
            agyrs_mcp::cli::subcommand_help_text("schema").expect("schema subcommand help");
        for flag in ["-h", "--help"] {
            let out = defaults.schema(&[flag.to_string()]);
            assert_eq!(out.exit_code, 0, "flag={flag}, stderr={}", out.stderr);
            assert!(out.stderr.is_empty());
            assert_eq!(out.stdout, expected);
            assert!(out.stdout.contains("Examples:"));
            assert!(out.stdout.contains("--pretty"));
            assert!(out.stdout.contains("--manifest"));
        }
    }

    #[test]
    fn max_result_size_meta_emits_only_above_default_inline_budget() {
        use agyrs_core::limits::DEFAULT_INLINE_MAX_BYTES;
        let defaults = Registry::select(Profile::All, None, None, false).expect("defaults");
        let batch_search = defaults.find("batch_search").expect("batch_search");
        let checkpoint = defaults.find("checkpoint").expect("checkpoint");

        let shell = defaults.shell_filter();
        let generic = |inline_max_bytes| HostProfile {
            kind: HostKind::Generic,
            inline_max_bytes,
        };
        let default_eager =
            batch_search.definition(true, generic(DEFAULT_INLINE_MAX_BYTES), &shell, None, true);
        assert_eq!(default_eager["_meta"]["anthropic/alwaysLoad"], true);
        assert!(
            default_eager["_meta"]
                .get("anthropic/maxResultSizeChars")
                .is_none(),
            "default inline budget must not inflate Turn-0 schema bytes"
        );
        let default_lazy =
            checkpoint.definition(false, generic(DEFAULT_INLINE_MAX_BYTES), &shell, None, true);
        assert!(default_lazy.get("_meta").is_none());

        let raised_eager = batch_search.definition(true, generic(65_536), &shell, None, true);
        assert_eq!(raised_eager["_meta"]["anthropic/alwaysLoad"], true);
        assert_eq!(
            raised_eager["_meta"]["anthropic/maxResultSizeChars"],
            65_536
        );
        let raised_lazy = checkpoint.definition(false, generic(65_536), &shell, None, true);
        assert_eq!(raised_lazy["_meta"]["anthropic/maxResultSizeChars"], 65_536);
    }

    #[test]
    fn apply_edits_open_world_hint_tracks_execution_capability() {
        let find_apply = |defs: &[Value]| {
            defs.iter()
                .find(|d| d["name"] == "apply_edits")
                .expect("apply_edits present")
                .clone()
        };
        let all_reg = Registry::select(Profile::All, None, None, false).expect("all");
        assert_eq!(
            find_apply(&all_reg.definitions())["annotations"]["openWorldHint"],
            json!(true)
        );
        let code_reg = Registry::select(Profile::Code, None, None, false).expect("code");
        assert_eq!(
            find_apply(&code_reg.definitions())["annotations"]["openWorldHint"],
            json!(false)
        );
        let edits_only =
            Registry::select(Profile::All, Some("apply_edits"), None, false).expect("edits_only");
        assert_eq!(
            find_apply(&edits_only.definitions())["annotations"]["openWorldHint"],
            json!(false)
        );
        let edits_with_exec = Registry::select(Profile::All, Some("apply_edits,exec"), None, false)
            .expect("edits_with_exec");
        assert_eq!(
            find_apply(&edits_with_exec.definitions())["annotations"]["openWorldHint"],
            json!(true)
        );
    }

    #[test]
    fn all_13_mcp_tools_share_strict_snake_case_title_and_closed_objects() {
        fn check_node(tool: &str, path: &str, node: &Value) {
            match node {
                Value::Object(map) => {
                    for forbidden in ["oneOf", "anyOf", "$ref"] {
                        assert!(
                            !map.contains_key(forbidden),
                            "{tool}.{path} uses {forbidden}"
                        );
                    }
                    if map.get("type").and_then(Value::as_str) == Some("object") {
                        assert_eq!(
                            map.get("additionalProperties"),
                            Some(&Value::Bool(false)),
                            "{tool}.{path} missing additionalProperties: false"
                        );
                    }
                    if map.get("type").and_then(Value::as_str) == Some("array") {
                        assert!(
                            map.get("items")
                                .and_then(Value::as_object)
                                .is_some_and(|items| !items.is_empty()),
                            "{tool}.{path} array schema missing non-empty items object (Gemini compatibility)"
                        );
                    }
                    if let Some(props) = map.get("properties").and_then(Value::as_object) {
                        for key in props.keys() {
                            assert!(
                                !key.bytes().any(|b| b.is_ascii_uppercase()),
                                "{tool}.{path}.{key} must be snake_case"
                            );
                        }
                    }
                    for (k, v) in map {
                        check_node(tool, &format!("{path}.{k}"), v);
                    }
                }
                Value::Array(items) => {
                    for (idx, item) in items.iter().enumerate() {
                        check_node(tool, &format!("{path}[{idx}]"), item);
                    }
                }
                _ => {}
            }
        }

        let all_names = Registry::all_tool_names().join(",");
        let all = Registry::select(Profile::All, Some(&all_names), None, false)
            .expect("all catalog tools");
        let defs = all.definitions();
        assert_eq!(defs.len(), 19);
        for def in &defs {
            let name = def["name"].as_str().expect("tool name");
            assert!(
                def["title"].as_str().is_some_and(|t| !t.trim().is_empty()),
                "{name} missing title"
            );
            check_node(name, "inputSchema", &def["inputSchema"]);
        }
    }

    #[test]
    fn schema_cli_stays_aligned_with_catalog_aliases_and_pretty_flags() {
        let to_args = |items: &[&str]| items.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let defaults = Registry::select(Profile::All, None, None, false).expect("defaults");
        let definitions = defaults.definitions();

        let all_out = defaults.schema(&[]);
        assert_eq!(all_out.exit_code, 0, "stderr: {}", all_out.stderr);
        assert!(
            !all_out.stdout.contains('\n'),
            "default schema output must be single-line compact JSON"
        );
        let all_json: Value = serde_json::from_str(&all_out.stdout).expect("valid schema json");
        let entries = all_json["tools"].as_array().expect("tools array");
        assert_eq!(entries.len(), definitions.len());

        for ((entry, spec), def) in entries
            .iter()
            .zip(defaults.enabled.iter())
            .zip(definitions.iter())
        {
            assert_eq!(entry["name"], spec.name);
            assert_eq!(entry["description"], def["description"]);
            assert_eq!(entry["inputSchema"], def["inputSchema"]);
            assert_eq!(entry["annotations"], def["annotations"]);
            if let Some(cli) = spec.cli {
                assert_eq!(entry["cli_subcommand"], cli);
                let by_cli = defaults.schema(&to_args(&[cli]));
                assert_eq!(by_cli.exit_code, 0, "cli={cli}, stderr={}", by_cli.stderr);
                let cli_json: Value = serde_json::from_str(&by_cli.stdout).expect("cli json");
                assert_eq!(&cli_json, entry);
            } else {
                assert!(entry.get("cli_subcommand").is_none());
            }

            let prefixed = format!("agyrs_agyrs_{}", spec.name);
            let by_prefixed = defaults.schema(&to_args(&[&prefixed]));
            assert_eq!(
                by_prefixed.exit_code, 0,
                "prefixed={prefixed}, stderr={}",
                by_prefixed.stderr
            );
            let prefixed_json: Value =
                serde_json::from_str(&by_prefixed.stdout).expect("prefixed json");
            assert_eq!(&prefixed_json, entry);
        }

        // job_wait is omitted from unified defaults, and enabled via explicit --tools.
        let omitted_job_wait = defaults.schema(&to_args(&["job-wait"]));
        assert_eq!(omitted_job_wait.exit_code, 2);
        assert!(
            omitted_job_wait
                .stderr
                .contains("is not enabled in the active profile/filter"),
            "stderr={}",
            omitted_job_wait.stderr
        );

        let all_names = Registry::all_tool_names().join(",");
        let full = Registry::select(Profile::All, Some(&all_names), None, false)
            .expect("explicit full catalog");
        let full_out = full.schema(&[]);
        assert_eq!(full_out.exit_code, 0, "stderr: {}", full_out.stderr);
        let full_json: Value = serde_json::from_str(&full_out.stdout).expect("full schema json");
        assert_eq!(
            full_json["tools"].as_array().map(Vec::len),
            Some(Registry::all_tool_names().len())
        );

        // Hyphenated shell tool name and inline --pretty=true / --pretty=false variants.
        let explicit_job_wait =
            Registry::select(Profile::All, Some("job_wait"), None, false).expect("job_wait");
        let pretty_true =
            explicit_job_wait.schema(&to_args(&["agyrs_agyrs_job_wait", "--pretty=true"]));
        assert_eq!(pretty_true.exit_code, 0, "stderr: {}", pretty_true.stderr);
        assert!(pretty_true.stdout.contains("\n  "));
        let pretty_json: Value = serde_json::from_str(&pretty_true.stdout).expect("pretty json");
        assert_eq!(pretty_json["name"], "job_wait");

        let by_hyphen = explicit_job_wait.schema(&to_args(&["job-wait", "--pretty=false"]));
        assert_eq!(by_hyphen.exit_code, 0, "stderr: {}", by_hyphen.stderr);
        assert!(!by_hyphen.stdout.contains('\n'));
        let hyphen_json: Value = serde_json::from_str(&by_hyphen.stdout).expect("hyphen json");
        assert_eq!(hyphen_json, pretty_json);

        let override_false =
            defaults.schema(&to_args(&["batch_search", "--pretty", "--pretty=false"]));
        assert_eq!(override_false.exit_code, 0);
        assert!(!override_false.stdout.contains('\n'));

        let bad_pretty = defaults.schema(&to_args(&["batch_search", "--pretty=maybe"]));
        assert_eq!(bad_pretty.exit_code, 2);

        let bad_prefixed = defaults.schema(&to_args(&["agyrs_agyrs_unknown"]));
        assert_eq!(bad_prefixed.exit_code, 2);
        assert!(bad_prefixed.stderr.contains("batch_search"));

        let extra = defaults.schema(&to_args(&["search", "outline"]));
        assert_eq!(extra.exit_code, 2);

        let literal_flag = defaults.schema(&to_args(&["--", "--pretty"]));
        assert_eq!(literal_flag.exit_code, 2);
    }

    #[test]
    fn schema_respects_active_profile_and_read_only_filter() {
        let to_args = |items: &[&str]| items.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        let ro = Registry::select(Profile::All, None, None, true).expect("read-only");
        for blocked in ["apply_edits", "exec"] {
            let out = ro.schema(&to_args(&[blocked]));
            assert_eq!(out.exit_code, 2, "blocked={blocked}");
            assert!(
                out.stderr
                    .contains("is not enabled in the active profile/filter")
                    && out.stderr.contains("Enabled tools:")
                    && out.stderr.contains("batch_search")
                    && out.stderr.contains("log_read"),
                "blocked={blocked}, stderr={}",
                out.stderr
            );
        }
        for allowed in ["batch_search", "log_read"] {
            let out = ro.schema(&to_args(&[allowed]));
            assert_eq!(out.exit_code, 0, "allowed={allowed}, stderr={}", out.stderr);
        }

        let code = Registry::select(Profile::Code, None, None, false).expect("code");
        let exec_err = code.schema(&to_args(&["exec"]));
        assert_eq!(exec_err.exit_code, 2);
        assert!(
            exec_err
                .stderr
                .contains("is not enabled in the active profile/filter")
                && exec_err.stderr.contains("Enabled tools:")
                && exec_err.stderr.contains("apply_edits"),
            "stderr={}",
            exec_err.stderr
        );
        let apply_ok = code.schema(&to_args(&["apply_edits"]));
        assert_eq!(apply_ok.exit_code, 0, "stderr={}", apply_ok.stderr);

        for (target, expected_cli, expected_action) in [
            ("diff_impact", "diff-impact", Some("diff_impact")),
            ("dep_graph", "dep-graph", Some("dep_graph")),
            ("affected_tests", "affected-tests", Some("affected_tests")),
            ("affected-tests", "affected-tests", Some("affected_tests")),
            ("symbol_refs", "refs", Some("symbol_refs")),
            ("refs", "refs", Some("symbol_refs")),
            ("task_context", "analyze task_context", Some("task_context")),
            ("patch_impact", "analyze patch_impact", Some("patch_impact")),
            ("pack_context", "pack", Some("pack_context")),
            ("pack", "pack", Some("pack_context")),
            ("diagnostics", "diagnostics", Some("diagnostics")),
            ("semantic_refs", "semantic-refs", Some("semantic_refs")),
            ("semantic-refs", "semantic-refs", Some("semantic_refs")),
            ("doctor", "doctor", None),
            ("port_listeners", "port-listeners", None),
            ("file_locks", "file-locks", None),
            (
                "lsp",
                "lsp",
                ANALYZE_ACTIONS
                    .contains(&"lsp_status")
                    .then_some("lsp_status"),
            ),
            (
                "lsp_status",
                "lsp",
                ANALYZE_ACTIONS
                    .contains(&"lsp_status")
                    .then_some("lsp_status"),
            ),
        ] {
            let moved = code.schema(&to_args(&[target]));
            assert_eq!(moved.exit_code, 2, "target={target}");
            assert!(
                moved
                    .stderr
                    .contains(&format!("moved to CLI: run 'agyrs {expected_cli} --help'")),
                "target={target}, stderr={}",
                moved.stderr
            );
            match expected_action {
                Some(action) => assert!(
                    moved
                        .stderr
                        .contains(&format!("(or MCP `analyze` with action '{action}')")),
                    "target={target}, stderr={}",
                    moved.stderr
                ),
                None => assert!(
                    !moved.stderr.contains("MCP `analyze`"),
                    "target={target}, stderr={}",
                    moved.stderr
                ),
            }
        }
    }

    #[test]
    fn shell_execution_does_not_grant_code_editing() {
        let registry = Registry::select(Profile::All, Some("exec,inspect"), None, false)
            .expect("mixed selection");
        assert!(registry.can_execute());
        assert!(!registry.can_edit());
    }

    #[test]
    fn rename_symbol_only_selection_enables_edit_capability_and_edit_shell_guide() {
        let only_rename = Registry::select(Profile::All, Some("rename_symbol"), None, false)
            .expect("rename_symbol selection");
        assert!(only_rename.can_edit());
        assert_eq!(
            crate::guides::enabled_prompt_names(&only_rename, HostKind::Generic),
            vec!["agyrs-code-intel-guide", "agyrs-edit-shell-guide"]
        );
        let prompt =
            crate::guides::get_prompt(&only_rename, "agyrs-edit-shell-guide", HostKind::Generic)
                .expect("edit-shell guide enabled");
        let text = prompt["messages"][0]["content"]["text"]
            .as_str()
            .expect("guide text");
        assert!(
            text.contains("rename_symbol"),
            "rename_symbol selection must expose full edit-shell guide:\n{text}"
        );

        let ro = Registry::select(Profile::All, None, None, true).expect("read-only");
        assert!(ro.find("rename_symbol").is_none());
    }
}

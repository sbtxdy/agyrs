//! Profile selection, dispatch ownership and CLI/schema metadata for one host.
use crate::ui_apps::{
    UI_APP_TOOL_SPECS, UI_INLINE_CARD_URI, UiToolSpec, find_ui_tool_spec, mcp_apps_enabled,
};
use agyrs_core::limits::{DEFAULT_INLINE_MAX_BYTES, resolve_inline_max_bytes};
use agyrs_mcp::cli::CliOutcome;
use agyrs_mcp::protocol::CodeTools;
use agyrs_mcp::tools::{TOOL_SPECS, ToolSpec};
use agyrs_shell::shared::schemas::tool_definition_by_name;
use agyrs_shell::shared::tools::{READ_ONLY_TOOLS, TOOL_NAMES, ToolFilter};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Profile {
    #[default]
    All,
    Code,
    Shell,
}

impl Profile {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "all" => Ok(Self::All),
            "code" => Ok(Self::Code),
            "shell" => Ok(Self::Shell),
            _ => Err(format!(
                "Unknown --profile '{value}'. Expected all, code or shell."
            )),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Engine {
    Code(&'static ToolSpec),
    Shell,
}

pub const DEFAULT_UNIFIED_SHELL_TOOLS: &[&str] = &["exec", "exec_batch", "log_read"];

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
    fn inline_ui_resource_uri(self, apps_enabled: bool) -> Option<&'static str> {
        if apps_enabled && matches!(self.name, "apply_edits" | "analyze") {
            Some(UI_INLINE_CARD_URI)
        } else {
            None
        }
    }

    fn apply_meta(
        value: &mut Value,
        eager: bool,
        inline_max_bytes: usize,
        ui_resource_uri: Option<&str>,
    ) {
        if let Some(map) = value.as_object_mut() {
            let mut meta = map
                .get("_meta")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if eager {
                meta.insert("anthropic/alwaysLoad".into(), Value::Bool(true));
            } else {
                meta.remove("anthropic/alwaysLoad");
            }
            // Only emit `anthropic/maxResultSizeChars` when the user explicitly raised the
            // inline budget above the default 9.8 KB ceiling; default Turn-0 schema bytes stay
            // unchanged while high-budget hosts avoid premature disk spilling.
            if inline_max_bytes > DEFAULT_INLINE_MAX_BYTES {
                meta.insert(
                    "anthropic/maxResultSizeChars".into(),
                    json!(inline_max_bytes),
                );
            } else {
                meta.remove("anthropic/maxResultSizeChars");
            }
            if let Some(uri) = ui_resource_uri {
                meta.insert("ui".into(), json!({ "resourceUri": uri }));
            } else {
                meta.remove("ui");
            }
            if meta.is_empty() {
                map.remove("_meta");
            } else {
                map.insert("_meta".into(), Value::Object(meta));
            }
        }
    }

    fn definition(
        self,
        eager: bool,
        inline_max_bytes: usize,
        can_execute: bool,
        ui_resource_uri: Option<&str>,
    ) -> Value {
        let mut value = match self.engine {
            Engine::Code(spec) => spec.build_definition_for(inline_max_bytes, can_execute),
            Engine::Shell => {
                tool_definition_by_name(self.name).expect("shell catalog entry has a schema")
            }
        };
        Self::apply_meta(&mut value, eager, inline_max_bytes, ui_resource_uri);
        value
    }

    fn admitted(self, profile: Profile) -> bool {
        match self.engine {
            Engine::Code(_) => profile != Profile::Shell,
            Engine::Shell => profile != Profile::Code,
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
        default_eager: matches!(
            spec.name,
            "batch_search" | "apply_edits" | "quick_outline" | "read_slices"
        ),
    });
    let shell = TOOL_NAMES.into_iter().map(|name| Entry {
        name,
        cli: (name == "exec").then_some(name),
        engine: Engine::Shell,
        read_only: READ_ONLY_TOOLS.contains(&name),
        default_enabled: DEFAULT_UNIFIED_SHELL_TOOLS.contains(&name),
        default_eager: name == "exec",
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
                    format!(
                        "Unknown or empty tool '{name}' in {flag}. Valid tools: {}",
                        catalog()
                            .map(|entry| entry.name)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })
        })
        .collect()
}

pub struct Registry {
    enabled: Vec<Entry>,
    eager: HashSet<String>,
    ui_tools: Vec<&'static UiToolSpec>,
}

impl Registry {
    pub fn select(
        profile: Profile,
        tools: Option<&str>,
        eager: Option<&str>,
        read_only: bool,
    ) -> Result<Self, String> {
        Self::select_with_apps(profile, tools, eager, read_only, mcp_apps_enabled())
    }

    pub fn select_with_apps(
        profile: Profile,
        tools: Option<&str>,
        eager: Option<&str>,
        read_only: bool,
        apps_enabled: bool,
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
        let has_code = enabled.iter().any(|e| matches!(e.engine, Engine::Code(_)));
        let ui_tools = if apps_enabled && profile != Profile::Shell && has_code {
            UI_APP_TOOL_SPECS.iter().collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            enabled,
            eager,
            ui_tools,
        })
    }

    pub fn has_ui_apps(&self) -> bool {
        !self.ui_tools.is_empty()
    }

    pub fn find_ui_tool(&self, raw: &str) -> Option<&'static UiToolSpec> {
        if !self.has_ui_apps() {
            return None;
        }
        let spec = find_ui_tool_spec(raw)?;
        self.ui_tools
            .iter()
            .copied()
            .find(|enabled| enabled.name == spec.name)
    }

    pub fn find(&self, raw: &str) -> Option<Entry> {
        let name = raw.strip_prefix("agyrs_agyrs_").unwrap_or(raw);
        self.enabled
            .iter()
            .copied()
            .find(|entry| entry.name == name)
    }

    pub fn is_shell_name(raw: &str) -> bool {
        TOOL_NAMES.contains(&raw.strip_prefix("agyrs_agyrs_").unwrap_or(raw))
    }

    pub fn cli_entry(name: &str) -> Option<Entry> {
        let canonical = if name == "run" { "exec" } else { name };
        catalog().find(|entry| {
            entry.cli == Some(canonical) || entry.cli.is_some() && entry.name == canonical
        })
    }

    pub fn can_execute(&self) -> bool {
        ["exec", "exec_batch", "job_start"]
            .iter()
            .any(|name| self.find(name).is_some())
    }

    pub fn can_edit(&self) -> bool {
        self.find("apply_edits").is_some() || self.find("checkpoint").is_some()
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

    #[cfg(test)]
    pub fn definitions(&self) -> Vec<Value> {
        let inline_max_bytes = resolve_inline_max_bytes(None);
        let can_execute = self.can_execute();
        let apps = self.has_ui_apps();
        let mut defs: Vec<Value> = self
            .enabled
            .iter()
            .map(|entry| {
                entry.definition(
                    self.eager.contains(entry.name),
                    inline_max_bytes,
                    can_execute,
                    entry.inline_ui_resource_uri(apps),
                )
            })
            .collect();
        defs.extend(self.ui_tools.iter().map(|spec| spec.definition()));
        defs
    }

    pub fn definitions_reusing_code(&self, code: &CodeTools) -> Vec<Value> {
        let max_bytes = resolve_inline_max_bytes(None);
        let can_execute = self.can_execute();
        let apps = self.has_ui_apps();
        let mut defs: Vec<Value> = self
            .enabled
            .iter()
            .map(|entry| {
                let eager = self.eager.contains(entry.name);
                let ui_uri = entry.inline_ui_resource_uri(apps);
                if matches!(entry.engine, Engine::Code(_))
                    && let Some(def) = code.tool_definition(entry.name)
                {
                    let mut value = def.clone();
                    Entry::apply_meta(&mut value, eager, max_bytes, ui_uri);
                    return value;
                }
                entry.definition(eager, max_bytes, can_execute, ui_uri)
            })
            .collect();
        defs.extend(self.ui_tools.iter().map(|spec| spec.definition()));
        defs
    }

    pub fn schema(&self, args: &[String]) -> CliOutcome {
        let mut pretty = false;
        let mut target = None;
        let mut literal = false;
        for arg in args {
            if literal {
                if target.is_none() {
                    target = Some(arg.as_str());
                    continue;
                }
                return CliOutcome::usage_err(format!("Unexpected schema argument '{arg}'."));
            }
            if arg == "--" {
                literal = true;
                continue;
            }
            let (flag, inline) = agyrs_mcp::cli::split_flag(arg);
            match flag {
                "--pretty" => match inline {
                    None => pretty = true,
                    Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                        "true" | "1" => pretty = true,
                        "false" | "0" => pretty = false,
                        _ => {
                            return CliOutcome::usage_err(format!(
                                "Invalid --pretty value '{raw}'. Expected true or false."
                            ));
                        }
                    },
                },
                "-h" | "--help" if inline.is_none() => {
                    return CliOutcome::ok(
                        agyrs_mcp::cli::subcommand_help_text("schema")
                            .unwrap_or("Usage: agyrs schema [TOOL] [--pretty]"),
                    );
                }
                s if s.starts_with('-') => {
                    return CliOutcome::usage_err(format!("Unknown schema option '{arg}'."));
                }
                s if target.is_none() => target = Some(s),
                s => return CliOutcome::usage_err(format!("Unexpected schema argument '{s}'.")),
            }
        }
        let inline_max_bytes = resolve_inline_max_bytes(None);
        let can_execute = self.can_execute();
        let apps = self.has_ui_apps();
        let build = |e: &Entry| {
            let mut value = e.definition(
                self.eager.contains(e.name),
                inline_max_bytes,
                can_execute,
                e.inline_ui_resource_uri(apps),
            );
            if let Some(name) = e.cli {
                value["cli_subcommand"] = json!(name);
            }
            value
        };
        let value = match target {
            Some(raw) => {
                let unprefixed = raw.strip_prefix("agyrs_agyrs_").unwrap_or(raw);
                let normalized = unprefixed.replace('-', "_");
                let matches_target = |e: &Entry| {
                    e.name == normalized || e.cli == Some(unprefixed) || e.cli == Some(raw)
                };
                if let Some(entry) = self.enabled.iter().copied().find(matches_target) {
                    build(&entry)
                } else {
                    let enabled_list = self
                        .enabled
                        .iter()
                        .map(|e| e.name)
                        .collect::<Vec<_>>()
                        .join(", ");
                    enum MovedHint {
                        Analyze {
                            cli: &'static str,
                            action: &'static str,
                        },
                        CliOnly {
                            cli: &'static str,
                        },
                    }
                    let moved = match normalized.as_str() {
                        "diff_impact" => Some(MovedHint::Analyze {
                            cli: "diff-impact",
                            action: "diff_impact",
                        }),
                        "dep_graph" => Some(MovedHint::Analyze {
                            cli: "dep-graph",
                            action: "dep_graph",
                        }),
                        "affected_tests" => Some(MovedHint::Analyze {
                            cli: "affected-tests",
                            action: "affected_tests",
                        }),
                        "symbol_refs" | "refs" => Some(MovedHint::Analyze {
                            cli: "refs",
                            action: "symbol_refs",
                        }),
                        "repo_map" => Some(MovedHint::Analyze {
                            cli: "repo-map",
                            action: "repo_map",
                        }),
                        "pack_context" | "pack" => Some(MovedHint::Analyze {
                            cli: "pack",
                            action: "pack_context",
                        }),
                        "doctor" => Some(MovedHint::CliOnly { cli: "doctor" }),
                        "port_listeners" => Some(MovedHint::CliOnly {
                            cli: "port-listeners",
                        }),
                        "file_locks" => Some(MovedHint::CliOnly { cli: "file-locks" }),
                        "diagnostics" => Some(MovedHint::CliOnly { cli: "diagnostics" }),
                        "semantic_refs" => Some(MovedHint::CliOnly {
                            cli: "semantic-refs",
                        }),
                        "lsp" | "lsp_status" => Some(MovedHint::CliOnly { cli: "lsp" }),
                        _ => None,
                    };
                    if let Some(hint) = moved {
                        let msg = match hint {
                            MovedHint::Analyze { cli, action } => format!(
                                "Tool '{normalized}' moved to CLI: run 'agyrs {cli} --help' (or MCP `analyze` with action '{action}'). Enabled tools: {enabled_list}"
                            ),
                            MovedHint::CliOnly { cli } => format!(
                                "Tool '{normalized}' moved to CLI: run 'agyrs {cli} --help'. Enabled tools: {enabled_list}"
                            ),
                        };
                        return CliOutcome::usage_err(msg);
                    }
                    if let Some(disabled) = catalog().find(matches_target) {
                        return CliOutcome::usage_err(format!(
                            "Tool '{}' is not enabled in the active profile/filter. Enabled tools: {enabled_list}",
                            disabled.name
                        ));
                    }
                    return CliOutcome::usage_err(format!(
                        "Unknown tool or subcommand '{raw}'. Enabled tools: {enabled_list}"
                    ));
                }
            }
            None => json!({"tools": self.enabled.iter().map(build).collect::<Vec<_>>()}),
        };
        if pretty {
            CliOutcome::ok(serde_json::to_string_pretty(&value).expect("JSON serialization"))
        } else {
            CliOutcome::ok(value.to_string())
        }
    }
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
    fn unified_catalog_preserves_full_schemas_and_filters_aliases() {
        let defaults = Registry::select(Profile::All, None, None, false).expect("defaults");
        assert_eq!(defaults.enabled.len(), 10);
        assert_eq!(defaults.eager.len(), 5);
        for expected in [
            "batch_search",
            "apply_edits",
            "quick_outline",
            "read_slices",
            "checkpoint",
            "analyze",
            "rename_symbol",
            "exec",
            "exec_batch",
            "log_read",
        ] {
            assert!(defaults.find(expected).is_some(), "missing {expected}");
        }
        for omitted in ["job_start", "job_wait", "job_list", "job_kill"] {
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
        let definitions = defaults.definitions();
        for (entry, schema) in defaults.enabled.iter().zip(definitions) {
            let original = match entry.engine {
                Engine::Code(spec) => spec
                    .build_definition_for(resolve_inline_max_bytes(None), defaults.can_execute()),
                Engine::Shell => tool_definition_by_name(entry.name).expect("shell schema"),
            };
            for field in ["inputSchema", "description", "annotations"] {
                assert_eq!(schema[field], original[field]);
            }
        }
        let names = catalog().map(|e| e.name).collect::<Vec<_>>().join(",");
        assert_eq!(
            Registry::select(Profile::All, Some(&names), None, false)
                .expect("all")
                .enabled
                .len(),
            14
        );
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
            .collect();
        let options = crate::options::Options::parse(args).expect("configured flags");
        let configured = Registry::select(
            options.profile,
            options.tools.as_deref(),
            options.eager.as_deref(),
            options.read_only,
        )
        .expect("configured registry");
        let defaults = Registry::select(Profile::All, None, None, false).expect("default registry");
        assert_eq!(configured.definitions(), defaults.definitions());
        let eager: HashSet<_> = server["tools"]
            .as_object()
            .expect("eager tools")
            .iter()
            .filter(|(_, cfg)| cfg["eager"] == true)
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(eager, defaults.eager);
    }

    #[test]
    fn unified_default_schema_byte_budgets_stay_bounded() {
        const MAX_UNIFIED_EAGER_SCHEMA_BYTES: usize = 14_000;
        const MAX_UNIFIED_ALL_SCHEMA_BYTES: usize = 28_000;

        let defaults = Registry::select(Profile::All, None, None, false).expect("defaults");
        let definitions = defaults.definitions();
        let mut eager_bytes = 0usize;
        let mut all_bytes = 0usize;
        for (entry, def) in defaults.enabled.iter().zip(&definitions) {
            let bytes = serde_json::to_string(def).expect("serialize tool").len();
            all_bytes += bytes;
            if defaults.eager.contains(entry.name) {
                eager_bytes += bytes;
            }
        }
        assert!(
            eager_bytes <= MAX_UNIFIED_EAGER_SCHEMA_BYTES,
            "unified eager 5-tool schema grew to {eager_bytes} B (limit {MAX_UNIFIED_EAGER_SCHEMA_BYTES} B)"
        );
        assert!(
            all_bytes <= MAX_UNIFIED_ALL_SCHEMA_BYTES,
            "unified default 10-tool schema grew to {all_bytes} B (limit {MAX_UNIFIED_ALL_SCHEMA_BYTES} B)"
        );
        let app_defs = &definitions[defaults.enabled.len()..];
        assert_eq!(app_defs.len(), 7);
        for app_def in app_defs {
            assert_eq!(app_def["_meta"]["ui"]["visibility"], json!(["app"]));
        }
        let apply_def = definitions
            .iter()
            .find(|d| d["name"] == "apply_edits")
            .expect("apply_edits");
        assert_eq!(apply_def["_meta"]["ui"]["resourceUri"], UI_INLINE_CARD_URI);
        let analyze_def = definitions
            .iter()
            .find(|d| d["name"] == "analyze")
            .expect("analyze");
        assert_eq!(
            analyze_def["_meta"]["ui"]["resourceUri"],
            UI_INLINE_CARD_URI
        );

        let no_apps = Registry::select_with_apps(Profile::All, None, None, false, false)
            .expect("no apps registry");
        assert!(!no_apps.has_ui_apps());
        let no_app_defs = no_apps.definitions();
        assert_eq!(no_app_defs.len(), defaults.enabled.len());
        let no_apps_apply = no_app_defs
            .iter()
            .find(|d| d["name"] == "apply_edits")
            .expect("apply_edits without apps");
        assert!(no_apps_apply["_meta"].get("ui").is_none());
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
        }
    }

    #[test]
    fn max_result_size_meta_emits_only_above_default_inline_budget() {
        let defaults = Registry::select(Profile::All, None, None, false).expect("defaults");
        let batch_search = defaults.find("batch_search").expect("batch_search");
        let checkpoint = defaults.find("checkpoint").expect("checkpoint");

        let can_execute = defaults.can_execute();
        let default_eager =
            batch_search.definition(true, DEFAULT_INLINE_MAX_BYTES, can_execute, None);
        assert_eq!(default_eager["_meta"]["anthropic/alwaysLoad"], true);
        assert!(
            default_eager["_meta"]
                .get("anthropic/maxResultSizeChars")
                .is_none(),
            "default inline budget must not inflate Turn-0 schema bytes"
        );
        let default_lazy =
            checkpoint.definition(false, DEFAULT_INLINE_MAX_BYTES, can_execute, None);
        assert!(default_lazy.get("_meta").is_none());

        let raised_eager = batch_search.definition(true, 65_536, can_execute, None);
        assert_eq!(raised_eager["_meta"]["anthropic/alwaysLoad"], true);
        assert_eq!(
            raised_eager["_meta"]["anthropic/maxResultSizeChars"],
            65_536
        );
        let raised_lazy = checkpoint.definition(false, 65_536, can_execute, None);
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
            .expect("all 14 catalog tools");
        let defs = all.definitions();
        assert_eq!(defs.len(), 21);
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
        let model_defs: Vec<_> = definitions
            .into_iter()
            .filter(|d| d["_meta"]["ui"]["visibility"].is_null())
            .collect();
        assert_eq!(entries.len(), model_defs.len());
        assert_eq!(entries.len(), 10);

        for ((entry, spec), def) in entries
            .iter()
            .zip(defaults.enabled.iter())
            .zip(model_defs.iter())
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

        for (target, expected_cli, expect_analyze) in [
            ("diff_impact", "diff-impact", true),
            ("dep_graph", "dep-graph", true),
            ("affected_tests", "affected-tests", true),
            ("affected-tests", "affected-tests", true),
            ("symbol_refs", "refs", true),
            ("refs", "refs", true),
            ("repo_map", "repo-map", true),
            ("pack_context", "pack", true),
            ("pack", "pack", true),
            ("doctor", "doctor", false),
            ("port_listeners", "port-listeners", false),
            ("file_locks", "file-locks", false),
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
            assert_eq!(
                moved.stderr.contains("MCP `analyze`"),
                expect_analyze,
                "target={target}, stderr={}",
                moved.stderr
            );
        }
    }
}

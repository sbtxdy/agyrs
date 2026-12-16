//! Embedded MCP Prompt and Resource exposure for both consolidated `agyrs` skill guides,
//! scoped dynamically by active [`Registry`] profile and `--read-only` capability.

use crate::registry::Registry;
use agyrs_core::limits::HostKind;
use agyrs_core::mcp_proto::RpcError;
use agyrs_core::rev::sha256_hex;
use agyrs_shell::shared::tools::{
    EMBEDDED_SKILL_MD as SHELL_SKILL_MD, ToolFilter, inspection_guide_body,
    inspection_guide_description, strip_frontmatter,
};
use serde_json::{Value, json};
use std::borrow::Cow;

const CODE_INTEL_SKILL_MD: &str = include_str!("../../../skills/agyrs-code-intel/SKILL.md");

#[derive(Clone, Copy)]
enum GuideScope {
    CodeIntel,
    EditShell,
}

#[derive(Clone, Copy)]
struct GuideSpec {
    scope: GuideScope,
    name: &'static str,
    prompt_name: &'static str,
    uri: &'static str,
    raw_markdown: &'static str,
}

const GUIDES: [GuideSpec; 2] = [
    GuideSpec {
        scope: GuideScope::CodeIntel,
        name: "agyrs-code-intel",
        prompt_name: "agyrs-code-intel-guide",
        uri: "skill://agyrs-code-intel/SKILL.md",
        raw_markdown: CODE_INTEL_SKILL_MD,
    },
    GuideSpec {
        scope: GuideScope::EditShell,
        name: "agyrs-edit-shell",
        prompt_name: "agyrs-edit-shell-guide",
        uri: "skill://agyrs-edit-shell/SKILL.md",
        raw_markdown: SHELL_SKILL_MD,
    },
];

fn is_enabled(spec: GuideSpec, registry: &Registry) -> bool {
    match spec.scope {
        GuideScope::CodeIntel => registry.has_code(),
        GuideScope::EditShell => registry.can_edit() || registry.has_shell(),
    }
}

struct Guide {
    description: Cow<'static, str>,
    text: String,
}

fn skill_markdown(name: &str, description: &str, body: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: {description}\n---\n\n{}\n",
        body.trim()
    )
}

fn render(spec: GuideSpec, registry: &Registry, host: HostKind) -> Guide {
    if matches!(spec.scope, GuideScope::EditShell)
        && !registry.can_edit()
        && !registry.can_execute()
    {
        let filter = registry.shell_filter();
        let description = inspection_guide_description(&filter);
        let body = inspection_guide_body(&filter);
        return Guide {
            text: skill_markdown(spec.name, &description, &body),
            description,
        };
    }
    render_template(spec, registry, host).expect("invalid embedded agyrs skill template")
}

fn render_template(
    spec: GuideSpec,
    registry: &Registry,
    host: HostKind,
) -> Result<Guide, &'static str> {
    let mut body = String::new();
    let mut tools = Vec::new();
    let mut include = true;
    let mut block = None;
    for line in strip_frontmatter(spec.raw_markdown).split_inclusive('\n') {
        let directive = line.trim();
        if directive.starts_with("<!-- agyrs:") {
            block = match (block, directive) {
                (None, "<!-- agyrs:host=codex -->") => Some(HostKind::Codex),
                (None, "<!-- agyrs:host=antigravity -->") => Some(HostKind::Antigravity),
                (None, "<!-- agyrs:host=generic -->") => Some(HostKind::Generic),
                (Some(_), "<!-- agyrs:end -->") => None,
                _ => return Err("unknown, nested or unmatched agyrs directive"),
            };
            continue;
        }
        if let Some(heading) = line.trim_end().strip_prefix("## ") {
            if block.is_some() {
                return Err("host blocks must stay inside one section");
            }
            include = match heading {
                "SessionStart snapshot first" => true,
                "Read-only CLI fallbacks" => [
                    "batch_search",
                    "quick_outline",
                    "read_slices",
                    "trace",
                    "changes",
                    "inspect",
                    "analyze",
                ]
                .into_iter()
                .all(|name| registry.find(name).is_some()),
                "Inline checks" => {
                    registry.can_execute()
                        && (registry.find("apply_edits").is_some()
                            || registry.find("rename_symbol").is_some())
                }
                "Atomic edit checks" => {
                    registry.can_execute() && registry.find("apply_edits").is_some()
                }
                "Windows runtimes" => registry.can_execute(),
                "Windows diagnostics" => registry.has_shell(),
                _ => heading
                    .strip_prefix('`')
                    .and_then(|rest| rest.split_once('`'))
                    .is_some_and(|(name, _)| {
                        if registry.find(name).is_none() {
                            return false;
                        }
                        tools.push(name);
                        true
                    }),
            };
        }
        if include && block.is_none_or(|required| required == host) {
            body.push_str(line);
        }
    }
    if block.is_some() {
        return Err("unclosed agyrs host block");
    }
    let description = if tools.is_empty() {
        Cow::Borrowed("Read the SessionStart workspace snapshot.")
    } else {
        Cow::Owned(format!("Usage and safety for {}.", tools.join(", ")))
    };
    let text = skill_markdown(spec.name, &description, &body);
    Ok(Guide { description, text })
}

pub fn skill_bundle(registry: &Registry, host: HostKind) -> Value {
    let mut skills = json!({});
    for spec in GUIDES {
        let text = is_enabled(spec, registry).then(|| render(spec, registry, host).text);
        skills[spec.name] = json!({
            "source_sha256": sha256_hex(spec.raw_markdown.replace("\r\n", "\n").as_bytes()),
            "text": text,
        });
    }
    json!({"skills": skills})
}

// Antigravity loads installed skills directly. Keep CLI exports independent of MCP discovery.
fn mcp_guides(registry: &Registry, host: HostKind) -> impl Iterator<Item = GuideSpec> + '_ {
    GUIDES
        .into_iter()
        .filter(move |spec| host != HostKind::Antigravity && is_enabled(*spec, registry))
}

pub fn enabled_prompt_names(registry: &Registry, host: HostKind) -> Vec<&'static str> {
    mcp_guides(registry, host)
        .map(|spec| spec.prompt_name)
        .collect()
}

pub fn list_prompts(registry: &Registry, host: HostKind) -> Value {
    let prompts: Vec<Value> = mcp_guides(registry, host)
        .map(|spec| {
            json!({
                "name": spec.prompt_name,
                "title": spec.name,
                "description": render(spec, registry, host).description,
            })
        })
        .collect();
    json!({ "prompts": prompts })
}

pub fn get_prompt(registry: &Registry, name: &str, host: HostKind) -> Result<Value, RpcError> {
    let Some(spec) = mcp_guides(registry, host).find(|spec| spec.prompt_name == name) else {
        return Err(RpcError::invalid_params(format!("Prompt {name} not found")));
    };
    let guide = render(spec, registry, host);
    Ok(json!({
        "description": guide.description,
        "messages": [{
            "role": "user",
            "content": {
                "type": "text",
                "text": strip_frontmatter(&guide.text),
            },
        }],
    }))
}

pub fn list_resources(registry: &Registry, host: HostKind) -> Value {
    let resources: Vec<Value> = mcp_guides(registry, host)
        .map(|spec| {
            let Guide { text, description } = render(spec, registry, host);
            json!({
                "uri": spec.uri,
                "name": format!("{} SKILL.md", spec.name),
                "description": description,
                "mimeType": "text/markdown",
                "size": text.len(),
                "_meta": {
                    "sha256": sha256_hex(text.as_bytes()),
                },
            })
        })
        .collect();
    json!({ "resources": resources })
}

/// Builds handshake `instructions` for the enabled shell tool subset in `filter`.
pub fn shell_instructions_for(filter: &ToolFilter) -> String {
    let can_exec = filter.can_execute();
    let mut workflow_clauses: Vec<String> = Vec::new();
    if filter.is_enabled("exec") {
        workflow_clauses.push("exec for one command or a simple sequence".to_string());
    }
    if filter.is_enabled("exec_batch") {
        workflow_clauses.push("exec_batch for 1-16 commands (parallel or DAG)".to_string());
    }
    let bg_tools: Vec<&str> = ["job_start", "job_wait", "job_list", "job_kill", "job_write"]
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
        "Follow cursor, hint, and read_hint;"
    } else {
        "Follow hint;"
    };
    let mut lines = if can_exec {
        vec!["Windows native shell (Git Bash, PowerShell 7, Python) MCP server. Runs with full user permissions outside any sandbox.".to_string()]
    } else if filter.is_enabled("job_kill") || filter.is_enabled("job_write") {
        vec!["Windows native shell (job management mode).".to_string()]
    } else {
        vec!["Windows native shell (read-only inspection mode).".to_string()]
    };
    if !workflow_clauses.is_empty() {
        lines.push(format!("Use {}.", workflow_clauses.join(", ")));
    }
    if !filter.is_enabled("job_wait")
        && (filter.is_enabled("exec") || filter.is_enabled("exec_batch"))
    {
        lines.push(format!(
            "Foreground commands run synchronously for at most {} ms.",
            agyrs_shell::shared::limits::FOREGROUND_MS
        ));
    }
    if can_exec {
        lines.push(
            "MSYS path conversion is off by default (use cygpath -m for native programs)."
                .to_string(),
        );
    }
    lines.push(format!(
        "{follow_clause} run CLI `agyrs doctor|port-listeners|file-locks --json` for diagnostics."
    ));
    lines.join("\n")
}

pub fn read_resource(registry: &Registry, uri: &str, host: HostKind) -> Result<Value, RpcError> {
    let Some(spec) = mcp_guides(registry, host).find(|spec| spec.uri == uri) else {
        let hint = if uri
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("file://"))
        {
            if registry.find("read_slices").is_some() {
                ". Read local files with read_slices using a filesystem path or with the host file reader."
            } else {
                ". Read local files with the host file reader."
            }
        } else {
            ""
        };
        return Err(RpcError::resource_not_found(format!(
            "Resource not found: {uri}{hint}"
        )));
    };
    let text = render(spec, registry, host).text;
    Ok(json!({
        "contents": [{
            "uri": spec.uri,
            "mimeType": "text/markdown",
            "text": text,
        }]
    }))
}

#[cfg(test)]
mod tests;

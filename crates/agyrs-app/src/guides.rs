//! Embedded MCP Prompt and Resource exposure for both consolidated `agyrs` skill guides,
//! scoped dynamically by active [`Registry`] profile and `--read-only` capability.

use crate::registry::Registry;
use agyrs_core::limits::HostKind;
use agyrs_core::mcp_proto::RpcError;
use agyrs_core::rev::sha256_hex;
use agyrs_shell::shared::tools::{
    EMBEDDED_SKILL_MD as SHELL_SKILL_MD, TOOL_NAMES as SHELL_TOOL_NAMES, ToolFilter,
    inspection_guide_body, inspection_guide_description, strip_frontmatter,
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
    text: Cow<'static, str>,
}

fn skill_markdown(name: &str, description: &str, body: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: {description}\n---\n\n{}\n",
        body.trim()
    )
}

fn rewrite_skill_line<'a>(
    spec: GuideSpec,
    line: &'a str,
    registry: &Registry,
    host: HostKind,
) -> Option<Cow<'a, str>> {
    match spec.scope {
        GuideScope::CodeIntel => {
            if host == HostKind::Antigravity && line.starts_with("- In Codex, ") {
                return None;
            }
            Some(Cow::Borrowed(line))
        }
        GuideScope::EditShell => {
            let mut out = Cow::Borrowed(line);
            let mut replace = |from: &str, to: &str| {
                if out.contains(from) {
                    out = Cow::Owned(out.replace(from, to));
                }
            };
            if !registry.can_execute() {
                replace(
                    "`structuredContent.write`, `syntax`, `rollback` and `tests` separately. `syntax` is not a build. `tests: \"zero\"` is not test coverage.",
                    "`structuredContent.write`, `syntax` and `rollback` separately. `syntax` is not a build.",
                );
            }
            match host {
                HostKind::Antigravity => {
                    replace(
                        " In Codex, discover deferred tools as needed and use native `apply_patch` when required.",
                        "",
                    );
                    replace(
                        "external built-in editor mutations (`edit_file` / `write_file` in Antigravity, `apply_patch` in Codex)",
                        "external built-in `edit_file` / `write_file` mutations",
                    );
                    replace(" In Codex read compact shell JSON from `content`.", "");
                    replace(
                        "Follow the host's native approval flow (Codex `exec_command`; Antigravity `run_command` for confirmation and `run_command` + `manage_task` for long-lived services).",
                        "Follow Antigravity's native approval flow: use `run_command` for confirmation and `run_command` + `manage_task` for long-lived services.",
                    );
                    replace(
                        "Codex sets `AGYRS_SHELL_SCRUB_ENV=1`; Antigravity defaults to `0` (opt in via `-ScrubEnv`).",
                        "Defaults to `AGYRS_SHELL_SCRUB_ENV=0` (opt in via `-ScrubEnv`).",
                    );
                }
                HostKind::Codex => {
                    replace(
                        "external built-in editor mutations (`edit_file` / `write_file` in Antigravity, `apply_patch` in Codex)",
                        "external built-in `apply_patch` mutations",
                    );
                    replace(
                        "Follow the host's native approval flow (Codex `exec_command`; Antigravity `run_command` for confirmation and `run_command` + `manage_task` for long-lived services).",
                        "Follow Codex's native approval flow: use `exec_command` for confirmation and long-lived services.",
                    );
                    replace(
                        "Codex sets `AGYRS_SHELL_SCRUB_ENV=1`; Antigravity defaults to `0` (opt in via `-ScrubEnv`).",
                        "Sets `AGYRS_SHELL_SCRUB_ENV=1` by default.",
                    );
                    replace(" Antigravity opts into job tools via `-ShellTools`.", "");
                }
                HostKind::Generic => {}
            }
            Some(out)
        }
    }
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
            text: Cow::Owned(skill_markdown(spec.name, &description, &body)),
            description,
        };
    }
    let mut body = String::new();
    let mut tools = Vec::new();
    let mut include = true;
    let mut complete = true;
    let mut customized = false;
    for line in strip_frontmatter(spec.raw_markdown).split_inclusive('\n') {
        if let Some(heading) = line.trim_end().strip_prefix("## ") {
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
            complete &= include;
        }
        if include {
            match rewrite_skill_line(spec, line, registry, host) {
                Some(Cow::Borrowed(same)) => body.push_str(same),
                Some(Cow::Owned(rewritten)) => {
                    customized = true;
                    body.push_str(&rewritten);
                }
                None => customized = true,
            }
        }
    }
    let description = if tools.is_empty() {
        Cow::Borrowed("Read the SessionStart workspace snapshot.")
    } else {
        Cow::Owned(format!("Usage and safety for {}.", tools.join(", ")))
    };
    let text = if complete && !customized {
        Cow::Borrowed(spec.raw_markdown)
    } else {
        Cow::Owned(skill_markdown(spec.name, &description, &body))
    };
    Guide { description, text }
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

pub fn enabled_prompt_names(registry: &Registry) -> Vec<&'static str> {
    GUIDES
        .iter()
        .copied()
        .filter(|spec| is_enabled(*spec, registry))
        .map(|spec| spec.prompt_name)
        .collect()
}

pub fn list_prompts(registry: &Registry, host: HostKind) -> Value {
    let prompts: Vec<Value> = GUIDES
        .iter()
        .copied()
        .filter(|spec| is_enabled(*spec, registry))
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
    let Some(spec) = GUIDES
        .iter()
        .copied()
        .find(|spec| spec.prompt_name == name && is_enabled(*spec, registry))
    else {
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
    let resources: Vec<Value> = GUIDES
        .iter()
        .copied()
        .filter(|spec| is_enabled(*spec, registry))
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

const FULL_SHELL_INSTRUCTIONS: &str = concat!(
    "Windows native shell (Git Bash, PowerShell 7, Python) MCP server. Runs with full user permissions outside any sandbox.\n",
    "Always pass absolute cwd when the tool accepts it.\n",
    "Chain dependent commands in exec, use exec_batch for 2-16 independent commands, job_start/job_wait/job_kill for background tasks, and log_read for snapshots or paging.\n",
    "MSYS path conversion is off by default (use cygpath -m for native programs). Follow cursor, hint, and read_hint; run CLI `agyrs doctor|port-listeners|file-locks --json` for diagnostics. Call prompt `agyrs-edit-shell-guide` or read `skill://agyrs-edit-shell/SKILL.md` for calling rules."
);

/// Builds handshake `instructions` for the enabled shell tool subset in `filter`.
pub fn shell_instructions_for(filter: &ToolFilter) -> Cow<'static, str> {
    if filter.enabled_tools() == SHELL_TOOL_NAMES {
        return Cow::Borrowed(FULL_SHELL_INSTRUCTIONS);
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
        "Follow cursor, hint, and read_hint;"
    } else {
        "Follow hint;"
    };
    let mut lines = if can_exec {
        vec![
            "Windows native shell (Git Bash, PowerShell 7, Python) MCP server. Runs with full user permissions outside any sandbox.".to_string(),
            "Always pass absolute cwd when the tool accepts it.".to_string(),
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
            "MSYS path conversion is off by default (use cygpath -m for native programs). {follow_clause} run CLI `agyrs doctor|port-listeners|file-locks --json` for diagnostics. Call prompt `agyrs-edit-shell-guide` or read `skill://agyrs-edit-shell/SKILL.md` for calling rules."
        ));
    } else {
        lines.push(format!(
            "{follow_clause} run CLI `agyrs doctor|port-listeners|file-locks --json` for diagnostics. Call prompt `agyrs-edit-shell-guide` for rules."
        ));
    }
    Cow::Owned(lines.join("\n"))
}

pub fn read_resource(registry: &Registry, uri: &str, host: HostKind) -> Result<Value, RpcError> {
    let Some(spec) = GUIDES
        .iter()
        .find(|spec| spec.uri == uri && is_enabled(**spec, registry))
    else {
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
    let text = render(*spec, registry, host).text;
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

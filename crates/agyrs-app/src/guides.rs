//! Embedded MCP Prompt and Resource exposure for both consolidated `agyrs` skill guides,
//! scoped dynamically by active [`Registry`] profile and `--read-only` capability.

use crate::registry::Registry;
use agyrs_core::mcp_proto::RpcError;
use agyrs_core::rev::sha256_hex;
use agyrs_shell::shared::tools::{
    EMBEDDED_SKILL_MD as SHELL_SKILL_MD, TOOL_NAMES as SHELL_TOOL_NAMES, ToolFilter,
    inspection_guide_body, inspection_guide_description, strip_frontmatter,
};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::sync::LazyLock;

const CODE_INTEL_SKILL_MD: &str = include_str!("../../../skills/agyrs-code-intel/SKILL.md");

#[derive(Clone, Copy)]
enum GuideScope {
    CodeIntel,
    EditShell,
}

#[derive(Clone, Copy)]
struct GuideSpec {
    scope: GuideScope,
    prompt_name: &'static str,
    prompt_title: &'static str,
    prompt_description: &'static str,
    uri: &'static str,
    resource_name: &'static str,
    resource_description: &'static str,
    raw_markdown: &'static str,
}

const GUIDES: [GuideSpec; 2] = [
    GuideSpec {
        scope: GuideScope::CodeIntel,
        prompt_name: "agyrs-code-intel-guide",
        prompt_title: "Code Intelligence & Static Analysis (agyrs)",
        prompt_description: "Token-budgeted recon, AST navigation, and static/LSP analysis for SessionStart snapshot, batch_search, quick_outline, read_slices, analyze, and CLI fallbacks.",
        uri: "skill://agyrs-code-intel/SKILL.md",
        resource_name: "agyrs-code-intel SKILL.md",
        resource_description: "Codebase recon, AST outlines/slices, and repository analysis playbook.",
        raw_markdown: CODE_INTEL_SKILL_MD,
    },
    GuideSpec {
        scope: GuideScope::EditShell,
        prompt_name: "agyrs-edit-shell-guide",
        prompt_title: "Atomic Edits & Windows Shell Playbook (agyrs)",
        prompt_description: "Safe multi-file CAS editing, rename_symbol, checkpoint rollback, and Windows native shell (exec, exec_batch, log_read, jobs, CLI diagnostics).",
        uri: "skill://agyrs-edit-shell/SKILL.md",
        resource_name: "agyrs-edit-shell SKILL.md",
        resource_description: "Atomic editing, checkpoints, and Windows shell execution usage rules.",
        raw_markdown: SHELL_SKILL_MD,
    },
];

static GUIDE_SHA256: LazyLock<[String; 2]> = LazyLock::new(|| {
    [
        sha256_hex(CODE_INTEL_SKILL_MD.as_bytes()),
        sha256_hex(SHELL_SKILL_MD.as_bytes()),
    ]
});

fn is_enabled(spec: GuideSpec, registry: &Registry) -> bool {
    let has_code = !registry.code_names().is_empty();
    let has_shell = !registry.shell_filter().enabled_tools().is_empty();
    let can_edit = registry.can_edit();
    match spec.scope {
        GuideScope::CodeIntel => has_code,
        GuideScope::EditShell => can_edit || has_shell,
    }
}

fn is_read_only_shell_guide(spec: GuideSpec, registry: &Registry) -> bool {
    matches!(spec.scope, GuideScope::EditShell) && !registry.can_edit() && !registry.can_execute()
}

fn prompt_description_for(spec: GuideSpec, registry: &Registry) -> Cow<'static, str> {
    if is_read_only_shell_guide(spec, registry) {
        inspection_guide_description(&registry.shell_filter())
    } else {
        Cow::Borrowed(spec.prompt_description)
    }
}

fn resource_text_for(spec: GuideSpec, registry: &Registry) -> Cow<'static, str> {
    if is_read_only_shell_guide(spec, registry) {
        inspection_guide_body(&registry.shell_filter())
    } else {
        Cow::Borrowed(spec.raw_markdown)
    }
}

fn prompt_body_for(spec: GuideSpec, registry: &Registry) -> Cow<'static, str> {
    if is_read_only_shell_guide(spec, registry) {
        return inspection_guide_body(&registry.shell_filter());
    }
    Cow::Borrowed(strip_frontmatter(spec.raw_markdown))
}

pub fn enabled_prompt_names(registry: &Registry) -> Vec<&'static str> {
    GUIDES
        .iter()
        .copied()
        .filter(|spec| is_enabled(*spec, registry))
        .map(|spec| spec.prompt_name)
        .collect()
}

pub fn list_prompts(registry: &Registry) -> Value {
    let prompts: Vec<Value> = GUIDES
        .iter()
        .copied()
        .filter(|spec| is_enabled(*spec, registry))
        .map(|spec| {
            json!({
                "name": spec.prompt_name,
                "title": spec.prompt_title,
                "description": prompt_description_for(spec, registry),
            })
        })
        .collect();
    json!({ "prompts": prompts })
}

pub fn get_prompt(registry: &Registry, name: &str) -> Result<Value, RpcError> {
    let Some(spec) = GUIDES
        .iter()
        .copied()
        .find(|spec| spec.prompt_name == name && is_enabled(*spec, registry))
    else {
        return Err(RpcError::invalid_params(format!("Prompt {name} not found")));
    };
    Ok(json!({
        "description": prompt_description_for(spec, registry),
        "messages": [{
            "role": "user",
            "content": {
                "type": "text",
                "text": prompt_body_for(spec, registry),
            },
        }],
    }))
}

pub fn list_resources(registry: &Registry) -> Value {
    let resources: Vec<Value> = GUIDES
        .iter()
        .enumerate()
        .filter(|(_, spec)| is_enabled(**spec, registry))
        .map(|(idx, spec)| {
            let text = resource_text_for(*spec, registry);
            let (description, sha256) = if is_read_only_shell_guide(*spec, registry) {
                (
                    inspection_guide_description(&registry.shell_filter()),
                    Cow::Owned(sha256_hex(text.as_bytes())),
                )
            } else {
                (
                    Cow::Borrowed(spec.resource_description),
                    Cow::Borrowed(GUIDE_SHA256[idx].as_str()),
                )
            };
            json!({
                "uri": spec.uri,
                "name": spec.resource_name,
                "description": description,
                "mimeType": "text/markdown",
                "size": text.len(),
                "_meta": {
                    "sha256": sha256,
                },
            })
        })
        .collect();
    json!({ "resources": resources })
}

const FULL_SHELL_INSTRUCTIONS: &str = concat!(
    "Windows native shell (Git Bash, PowerShell 7, Python) MCP server. Runs with full user permissions outside any sandbox.\n",
    "Omit cwd when a single workspace is active; pass absolute cwd for multi-root or external targets.\n",
    "Chain dependent commands in exec, use exec_batch for 2-16 independent commands, job_start/job_wait/job_kill for background tasks, and log_read for snapshots or paging.\n",
    "MSYS path conversion is off by default (use cygpath -m for native programs). Follow hint and read_hint; run CLI `agyrs doctor|port-listeners|file-locks --json` for diagnostics. Call prompt `agyrs-edit-shell-guide` or read `skill://agyrs-edit-shell/SKILL.md` for calling rules."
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
        "Follow hint and read_hint;"
    } else {
        "Follow hint;"
    };
    let mut lines = if can_exec {
        vec![
            "Windows native shell (Git Bash, PowerShell 7, Python) MCP server. Runs with full user permissions outside any sandbox.".to_string(),
            "Omit cwd when a single workspace is active; pass absolute cwd for multi-root or external targets.".to_string(),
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

pub fn read_resource(registry: &Registry, uri: &str) -> Result<Value, RpcError> {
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
    let text = resource_text_for(*spec, registry);
    Ok(json!({
        "contents": [{
            "uri": spec.uri,
            "mimeType": "text/markdown",
            "text": text,
        }]
    }))
}

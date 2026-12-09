//! Embedded MCP Prompt and Resource exposure for all four `agyrs` skill guides,
//! scoped dynamically by active [`Registry`] profile and `--read-only` capability.

use crate::registry::Registry;
use agyrs_core::mcp_proto::RpcError;
use agyrs_shell::mcp::sha256_hex;
use agyrs_shell::shared::tools::{
    EMBEDDED_SKILL_MD as SHELL_SKILL_MD, inspection_guide_body, inspection_guide_description,
    strip_frontmatter,
};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::sync::LazyLock;

const RECON_SKILL_MD: &str = include_str!("../../../skills/agyrs-recon/SKILL.md");
const ATOMIC_REFACTOR_SKILL_MD: &str =
    include_str!("../../../skills/agyrs-atomic-refactor/SKILL.md");
const CLI_SKILL_MD: &str = include_str!("../../../skills/agyrs-cli/SKILL.md");

#[derive(Clone, Copy)]
enum GuideScope {
    Recon,
    AtomicRefactor,
    Cli,
    Shell,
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

const GUIDES: [GuideSpec; 4] = [
    GuideSpec {
        scope: GuideScope::Recon,
        prompt_name: "agyrs-recon-guide",
        prompt_title: "Codebase Recon & Blast-Radius Mapping (agyrs)",
        prompt_description: "Read-only 4-step recon workflow for snapshot, batch_search, quick_outline, read_slices, and CLI diff-impact/dep-graph/refs/repo-map/pack.",
        uri: "skill://agyrs-recon/SKILL.md",
        resource_name: "agyrs-recon SKILL.md",
        resource_description: "Token-budgeted codebase recon and blast-radius mapping playbook.",
        raw_markdown: RECON_SKILL_MD,
    },
    GuideSpec {
        scope: GuideScope::AtomicRefactor,
        prompt_name: "agyrs-atomic-refactor-guide",
        prompt_title: "Atomic Multi-File Refactor & Compact Verify Loop (agyrs)",
        prompt_description: "Safe multi-file CAS editing, strict syntax gating, inline verify, and checkpoint rollback rules.",
        uri: "skill://agyrs-atomic-refactor/SKILL.md",
        resource_name: "agyrs-atomic-refactor SKILL.md",
        resource_description: "Multi-file atomic refactoring and noise-compacted verify playbook.",
        raw_markdown: ATOMIC_REFACTOR_SKILL_MD,
    },
    GuideSpec {
        scope: GuideScope::Cli,
        prompt_name: "agyrs-cli-guide",
        prompt_title: "Standalone agyrs CLI Playbook",
        prompt_description: "CLI subcommands (snapshot, outline, read, search, apply, checkpoint, diff-impact, affected-tests, dep-graph, refs, repo-map, pack, verify, schema).",
        uri: "skill://agyrs-cli/SKILL.md",
        resource_name: "agyrs-cli SKILL.md",
        resource_description: "Standalone agyrs CLI command selection, exit codes, and JSON stdin patterns.",
        raw_markdown: CLI_SKILL_MD,
    },
    GuideSpec {
        scope: GuideScope::Shell,
        prompt_name: "agyrs-shell-guide",
        prompt_title: "How to drive the Windows shell through agyrs-shell",
        prompt_description: "Call this prompt once to load the exact calling rules for exec, batches, background jobs, and paging.",
        uri: "skill://agyrs-shell/SKILL.md",
        resource_name: "agyrs-shell SKILL.md",
        resource_description: "Usage rules and examples for agyrs-shell tools (exec, exec_batch, jobs, logs, diagnostics).",
        raw_markdown: SHELL_SKILL_MD,
    },
];

static GUIDE_SHA256: LazyLock<[String; 4]> = LazyLock::new(|| {
    [
        sha256_hex(RECON_SKILL_MD.as_bytes()),
        sha256_hex(ATOMIC_REFACTOR_SKILL_MD.as_bytes()),
        sha256_hex(CLI_SKILL_MD.as_bytes()),
        sha256_hex(SHELL_SKILL_MD.as_bytes()),
    ]
});

fn is_enabled(spec: GuideSpec, registry: &Registry) -> bool {
    let has_code = !registry.code_names().is_empty();
    let has_shell = !registry.shell_filter().enabled_tools().is_empty();
    let can_edit = registry.can_edit();
    match spec.scope {
        GuideScope::Recon => has_code,
        GuideScope::AtomicRefactor => can_edit,
        GuideScope::Cli => has_code && can_edit,
        GuideScope::Shell => has_shell,
    }
}

fn prompt_description_for(spec: GuideSpec, registry: &Registry) -> Cow<'static, str> {
    if matches!(spec.scope, GuideScope::Shell) && !registry.can_execute() {
        inspection_guide_description(&registry.shell_filter())
    } else {
        Cow::Borrowed(spec.prompt_description)
    }
}

fn resource_text_for(spec: GuideSpec, registry: &Registry) -> Cow<'static, str> {
    if matches!(spec.scope, GuideScope::Shell) && !registry.can_execute() {
        inspection_guide_body(&registry.shell_filter())
    } else {
        Cow::Borrowed(spec.raw_markdown)
    }
}

fn prompt_body_for(spec: GuideSpec, registry: &Registry) -> Cow<'static, str> {
    if matches!(spec.scope, GuideScope::Shell) && !registry.can_execute() {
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
            let (description, sha256) =
                if matches!(spec.scope, GuideScope::Shell) && !registry.can_execute() {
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

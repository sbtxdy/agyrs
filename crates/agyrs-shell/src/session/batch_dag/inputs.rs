//! Distinguish hints about direct OUT_/FILE_ reads from actual data edges.
//! Only validated inputs may supply values or affect scheduling.

use super::{
    BatchCommandItem, DAG_OUT_ENV_MAX_BYTES, DAG_TOTAL_OUT_ENV_CAP_BYTES, DagScheduler,
    INPUT_WARNING_PREFIX, MAX_BATCH_COMMANDS, MAX_DAG_ID_LEN,
};
use crate::exec::Runtime;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct InputRef {
    // Keep the original whole-token inference for already declared dependencies.
    pub(super) mentioned: bool,
    inline: bool,
    file: bool,
    case_mismatch: bool,
    used_bash: bool,
    used_pwsh: bool,
}

pub(crate) type InputRefs = [InputRef; MAX_BATCH_COMMANDS];

/// Recognize common direct environment reads. A bare word in source, argv or stdin
/// is useful for legacy inference but is too weak to warn about a missing edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadStyle {
    Bash,
    PowerShell,
    Environment,
}

fn inside_single_quotes(prefix: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in prefix.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        }
    }
    in_single
}

fn direct_read(full_prefix: &str) -> Option<ReadStyle> {
    let tail = &full_prefix[full_prefix.ceil_char_boundary(full_prefix.len().saturating_sub(40))..];
    let lower = tail.to_ascii_lowercase();
    for (marker, style) in [
        ("$", ReadStyle::Bash),
        ("${", ReadStyle::Bash),
        ("${#", ReadStyle::Bash),
        ("$env:", ReadStyle::PowerShell),
        ("${env:", ReadStyle::PowerShell),
    ] {
        if let Some(lhs) = lower.strip_suffix(marker) {
            let before_marker = &full_prefix[..full_prefix.len() - marker.len()];
            if inside_single_quotes(before_marker) {
                return None;
            }
            return (!lhs.ends_with(['\\', '`'])).then_some(style);
        }
    }
    let before_key = lower.trim_end_matches(['\'', '"', ' ', '\t']);
    [
        "environ[",
        "environ.get(",
        "getenv(",
        "process.env.",
        "process.env[",
    ]
    .iter()
    .any(|marker| before_key.ends_with(marker))
    .then_some(ReadStyle::Environment)
}

pub(super) fn scan(item: &BatchCommandItem, ids: &HashMap<String, (usize, String)>) -> InputRefs {
    static VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i-u:\b(?:OUT|FILE)_[a-z_][a-z_0-9]*\b)").expect("ASCII DAG variable")
    });
    let mut refs = InputRefs::default();
    if ids.is_empty() || item.inputs.as_ref().is_some_and(Vec::is_empty) {
        return refs;
    }
    for text in std::iter::once(item.command.as_str())
        .chain(item.args.iter().flatten().map(String::as_str))
        .chain(item.stdin.as_deref())
    {
        for token in VARIABLE.find_iter(text) {
            let key = token.as_str();
            let (kind, suffix) = key.split_once('_').expect("variable prefix");
            if suffix.len() > MAX_DAG_ID_LEN {
                continue;
            }
            let Some((index, id)) = ids.get(&suffix.to_ascii_lowercase()) else {
                continue;
            };
            let used = &mut refs[*index];
            used.mentioned = true;
            if let Some(style) = direct_read(&text[..token.start()]) {
                used.used_bash |= style == ReadStyle::Bash;
                used.used_pwsh |= style == ReadStyle::PowerShell;
                let is_file = kind.eq_ignore_ascii_case("FILE");
                used.inline |= !is_file;
                used.file |= is_file;
                used.case_mismatch |=
                    style == ReadStyle::Bash && (suffix != id || !matches!(kind, "OUT" | "FILE"));
            }
        }
    }
    refs
}

/// Remove both members of each supplied pair from the inherited environment.
/// A missing channel must not fall back to a previous OUT_x or FILE_x value.
/// The launcher subsequently merges just the channels prepared for this consumer.
pub(in crate::session) fn inherited_env(
    parent: &[(String, String)],
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    fn suffix(key: &str) -> Option<&str> {
        let (prefix, id) = key.split_once('_')?;
        (prefix.eq_ignore_ascii_case("OUT") || prefix.eq_ignore_ascii_case("FILE")).then_some(id)
    }
    if extra.is_empty() {
        return parent.to_vec();
    }
    parent
        .iter()
        .filter(|(key, _)| {
            !suffix(key).is_some_and(|id| {
                extra.iter().any(|(other, _)| {
                    suffix(other).is_some_and(|other_id| other_id.eq_ignore_ascii_case(id))
                })
            })
        })
        .cloned()
        .collect()
}

impl DagScheduler {
    /// Check the actual per-consumer bindings, including aggregate environment
    /// limits. Keep this advisory so fallback-aware scripts retain their behavior.
    pub(in crate::session) fn input_warning(
        &self,
        idx: usize,
        env: &[(String, String)],
    ) -> Option<String> {
        let item = &self.items[idx];
        let mut problems = Vec::new();
        for (u, source) in self.items.iter().enumerate() {
            let Some(id) = source.id.as_deref().filter(|_| u != idx) else {
                continue;
            };
            let used = item.input_refs[u];
            if !item.inputs.contains(&u) {
                if used.inline || used.file {
                    let key = if used.inline { "OUT" } else { "FILE" };
                    problems.push(format!("{key}_{id} was not bound. Add \"{id}\" to inputs."));
                }
                continue;
            }
            let key = if used.file { "FILE" } else { "OUT" };
            match item.request.shell {
                Runtime::Pwsh if used.used_bash => problems.push(format!(
                    "{key}_{id} is an environment variable. Use $env:{key}_{id} in PowerShell."
                )),
                Runtime::Bash if used.used_pwsh && !used.used_bash => problems.push(format!(
                    "{key}_{id} uses Bash syntax here. Read ${key}_{id}."
                )),
                Runtime::Bash if used.case_mismatch => problems.push(format!(
                    "names are case-sensitive in Bash. Use OUT_{id} or FILE_{id}."
                )),
                _ => {}
            }
            let binds = |key: &str| env.iter().any(|(k, _)| k == key);
            let file_only = used.file && !used.inline;
            if file_only && !binds(&format!("FILE_{id}")) {
                problems.push(format!(
                    "FILE_{id} is unavailable for small output. Set raw_file:true on {id} to always create it."
                ));
                continue;
            }
            let state = self.state.lock();
            let Some(Ok(output)) = state.outputs[u].as_ref() else {
                continue;
            };
            // The normal FILE contains decoded text. Only raw_file guarantees
            // that an original malformed sequence survives decoding unchanged.
            let inline = !file_only && binds(&format!("OUT_{id}"));
            let loss = output.decode_loss && (inline || !source.raw_file);
            let missing = !inline && !used.file;
            let nul = inline && output.stripped_nul;
            if !loss && !missing && !nul {
                continue;
            }
            let mut issue = String::new();
            if missing {
                let limit = if output.inline.is_none() {
                    format!("{DAG_OUT_ENV_MAX_BYTES} bytes per value")
                } else {
                    format!("{DAG_TOTAL_OUT_ENV_CAP_BYTES} bytes total")
                };
                issue.push_str(&format!("OUT_{id} exceeds {limit}. "));
            }
            if loss {
                let key = if inline { "OUT" } else { "FILE" };
                issue.push_str(&format!("{key}_{id} contains decoding replacements. "));
            }
            if nul {
                issue.push_str(&format!("OUT_{id} dropped NUL bytes. "));
            }
            if (loss || nul) && !source.raw_file {
                issue.push_str(&format!("Set raw_file:true on {id} and read FILE_{id}."));
            } else {
                issue.push_str(&format!("Read FILE_{id}."));
            }
            problems.push(issue);
        }
        let first = problems.first()?;
        let mut text = format!("{INPUT_WARNING_PREFIX}{first}");
        if let Some(second) = problems.get(1) {
            text.push(' ');
            text.push_str(second);
        }
        if problems.len() > 2 {
            text.push_str(&format!(" (+{} more)", problems.len() - 2));
        }
        Some(text)
    }
}

pub(in crate::session) fn append_warning(result: &mut Value, warning: String) {
    if let Some(obj) = result.as_object_mut()
        && let Some(warnings) = obj
            .entry("warnings")
            .or_insert_with(|| json!([]))
            .as_array_mut()
    {
        warnings.push(Value::String(warning));
    }
}

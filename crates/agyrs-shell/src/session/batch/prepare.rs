//! Validate all items before dispatch and merge shared settings with command overrides.

use super::{BatchRequest, PreparedBatchItem};
use crate::session::batch_dag::validate_dag_graph;
use crate::session::service::{OneShotExecInput, validate_execute_request_with_cache};
use crate::shared::limits::{
    FOREGROUND_MS, MAX_BATCH_COMMANDS, MAX_CONCURRENCY, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS,
    OUTPUT_CAP_BYTES, QUEUE_FLOOR_MS,
};
use regex::Regex;
use std::collections::HashMap;
use std::sync::Arc;

const MAX_ITEM_NAME_UTF16: usize = 64;

/// Validate batch-level settings and every command item BEFORE dispatching the first item.
///
/// Batch-level errors report the top-level field name; per-item validation errors are
/// prefixed with `commands[<0-based index>]: `.
pub fn prepare_batch_items(req: &BatchRequest) -> Result<Vec<PreparedBatchItem>, String> {
    if req.commands.is_empty() || req.commands.len() > MAX_BATCH_COMMANDS {
        return Err(format!(
            "commands must contain between 1 and {MAX_BATCH_COMMANDS} items."
        ));
    }
    if let Some(c) = req.concurrency
        && (c == 0 || c > MAX_CONCURRENCY)
    {
        return Err(format!(
            "concurrency must be between 1 and {MAX_CONCURRENCY}."
        ));
    }
    if let Some(fms) = req.foreground_wait_ms
        && (fms <= QUEUE_FLOOR_MS || fms > FOREGROUND_MS)
    {
        return Err(format!(
            "foreground_wait_ms must be between {} and {FOREGROUND_MS}.",
            QUEUE_FLOOR_MS + 1
        ));
    }
    if let Some(tms) = req.timeout_ms
        && !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&tms)
    {
        return Err(format!(
            "timeout_ms must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}."
        ));
    }
    if let Some(ref shared_opts) = req.options {
        shared_opts.validate_bounds_only()?;
    }
    let dag = validate_dag_graph(&req.commands)?;

    let mut filter_cache: HashMap<(String, bool), Regex> = HashMap::new();
    let mut prepared = Vec::with_capacity(req.commands.len());

    for (index, item) in req.commands.iter().enumerate() {
        if let Some(bytes) = item.reserve_output_bytes
            && !(1..=OUTPUT_CAP_BYTES).contains(&bytes)
        {
            return Err(format!(
                "commands[{index}]: reserve_output_bytes must be between 1 and {OUTPUT_CAP_BYTES}."
            ));
        }
        if let Some(ref name) = item.name {
            let len = name.encode_utf16().count();
            if name.is_empty() || len > MAX_ITEM_NAME_UTF16 {
                return Err(format!(
                    "commands[{index}]: name must be 1 to {MAX_ITEM_NAME_UTF16} characters."
                ));
            }
        }
        let mut effective = OneShotExecInput {
            command: (!item.command.is_empty()).then(|| item.command.clone()),
            program: item.program.clone(),
            args: item.args.clone(),
            shell: item.shell.or(req.shell),
            cwd: item.cwd.clone().or_else(|| req.cwd.clone()),
            stdin: item.stdin.clone(),
            login: item.login.or(req.login),
            timeout_ms: item.timeout_ms.or(req.timeout_ms),
            verify_record: None,
            options: item.options.as_ref().map_or_else(
                || req.options.clone().unwrap_or_default(),
                |options| options.with_defaults(req.options.as_ref()),
            ),
        }
        .into_execute_request()
        .map_err(|msg| format!("commands[{index}]: {msg}"))?;
        effective.one_shot = false;
        let validated = validate_execute_request_with_cache(&effective, &mut filter_cache)
            .map_err(|msg| format!("commands[{index}]: {msg}"))?;
        prepared.push(PreparedBatchItem {
            id: item.id.clone(),
            mutex: item
                .mutex
                .as_ref()
                .map(|tag| Arc::from(tag.to_ascii_lowercase())),
            name: item.name.clone(),
            request: effective,
            reserve_output_bytes: item.reserve_output_bytes,
            filter: validated.filter,
            after: dag.after[index].clone(),
            after_any: dag.after_any[index].clone(),
            inputs: dag.inputs[index].clone(),
            input_refs: dag.input_refs[index],
            capture_stdout: dag.inputs.iter().any(|sources| sources.contains(&index)),
            finally: item.finally.unwrap_or(false),
            raw_file: item.raw_file.unwrap_or(false),
        });
    }

    Ok(prepared)
}

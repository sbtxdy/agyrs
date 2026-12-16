//! Validate wait and paging options before acquiring stream leases.

use super::{PreparedRead, ReadJobRequest};
use crate::exec::validate_common_option_bounds;
use crate::jobs::registry::JobRegistry;
use crate::jobs::service::{ReadOptions, ReadTarget, StreamSelection};
use crate::jobs::wait::{validate_merged_readiness, validate_readiness};
use crate::output::compile_log_pattern;
use crate::shared::limits::MAX_MATCHES_CAP;

fn validate_read_options(opts: &ReadOptions) -> Result<(), String> {
    validate_common_option_bounds(None, opts.tail_bytes, opts.tail_lines, opts.context_lines)?;
    if opts.verify_compact == Some(crate::exec::VerifyCompact::Auto) {
        return Err("verify_compact auto is only available for exec and exec_batch.".into());
    }
    if let Some(n) = opts.max_matches
        && (n == 0 || n > MAX_MATCHES_CAP)
    {
        return Err(format!(
            "options.max_matches must be between 1 and {MAX_MATCHES_CAP}."
        ));
    }
    Ok(())
}

impl ReadJobRequest {
    pub(crate) fn validate_failure_context(&self) -> Result<(), String> {
        if !self.failure_context {
            return Ok(());
        }
        let allowed = ReadOptions {
            encoding: self.options.encoding,
            ..ReadOptions::default()
        };
        if self.job_id.is_some() == self.log_id.is_some()
            || self.stream.is_some()
            || self.offset_bytes.is_some()
            || self.stderr_offset_bytes.is_some()
            || self.wait_ms.is_some()
            || self.wait_for_output
            || self.ready.is_some()
            || self.options != allowed
            || self.include_output == Some(false)
        {
            return Err(
                "failure_context reads both streams. Supply one job_id or log_id and optional options.encoding.".into(),
            );
        }
        Ok(())
    }
}

/// Strictly validate `req` against stream selection, merged-stderr rules, wait-option mutual
/// exclusion, and precompile `filter_regex` / `ready.text` regexes.
pub fn prepare_read(req: &ReadJobRequest, registry: &JobRegistry) -> Result<PreparedRead, String> {
    req.validate_failure_context()?;
    let readiness = req.ready.is_some();
    let text_wait = req.ready.as_ref().is_some_and(|r| r.text.is_some());
    let has_abort = req
        .ready
        .as_ref()
        .is_some_and(|r| r.abort_on_text.is_some() || r.abort_on_error);
    let search = text_wait || has_abort;

    let ready_pattern = match req.ready.as_ref() {
        Some(ready) => validate_readiness(ready, false)?,
        None => None,
    };
    validate_read_options(&req.options)?;
    if (req.options.visible_offset_bytes.is_some()
        || req.options.stderr_visible_offset_bytes.is_some())
        && (!req.options.effective_strip_ansi() || req.include_output == Some(false))
    {
        return Err("Visible offsets require output with strip_ansi enabled.".into());
    }
    if req.options.verify_compact.unwrap_or_default().applies(true)
        && (req.options.filter_regex.is_some()
            || req.options.tail_bytes.is_some()
            || req.options.tail_lines.is_some()
            || req.options.context_lines.is_some()
            || req.options.max_matches.is_some()
            || req.offset_bytes.is_some()
            || req.stderr_offset_bytes.is_some()
            || req.include_output == Some(false))
    {
        return Err(
            "verify_compact cannot be combined with filter_regex, tail_bytes, tail_lines, context_lines, max_matches, byte offsets, or include_output: false."
                .to_string(),
        );
    }
    if req.options.digest == Some(true)
        && (req.options.verify_compact.unwrap_or_default().applies(true)
            || req.options.filter_regex.is_some()
            || req.options.tail_bytes.is_some()
            || req.options.tail_lines.is_some()
            || req.options.context_lines.is_some()
            || req.options.max_matches.is_some()
            || req.offset_bytes.is_some()
            || req.stderr_offset_bytes.is_some()
            || req.include_output == Some(false))
    {
        return Err(
            "digest cannot be combined with verify_compact, filter_regex, tail_bytes, tail_lines, context_lines, max_matches, byte offsets, or include_output: false."
                .to_string(),
        );
    }

    if req.wait_for_output && (readiness || req.options.tail_lines.is_some()) {
        return Err("wait_for_output cannot be combined with ready or tail_lines.".to_string());
    }
    if req.log_id.is_some()
        && (req.job_id.is_some() || readiness || req.wait_ms.is_some() || req.wait_for_output)
    {
        return Err(
            "A foreground log supports immediate reads only. Use log_read with log_id.".to_string(),
        );
    }

    let include_output = req.include_output.unwrap_or(
        !readiness
            || req.wait_for_output
            || req.offset_bytes.is_some()
            || req.stderr_offset_bytes.is_some(),
    );
    let searched = if text_wait && has_abort {
        StreamSelection::Both
    } else {
        req.ready
            .as_ref()
            .and_then(|r| r.stream)
            .unwrap_or(StreamSelection::Both)
    };
    let output_stream = req.stream.unwrap_or(StreamSelection::Both);

    for (stream_name, offset, visible) in [
        ("stdout", req.offset_bytes, req.options.visible_offset_bytes),
        (
            "stderr",
            req.stderr_offset_bytes,
            req.options.stderr_visible_offset_bytes,
        ),
    ] {
        if visible.is_some() && offset.is_none() {
            return Err(format!(
                "The {stream_name} visible offset requires its byte offset."
            ));
        }
        if offset.is_none() || (!search && !include_output && !req.wait_for_output) {
            continue;
        }
        if search && searched.includes_name(stream_name) {
            continue;
        }
        if (include_output || req.wait_for_output) && output_stream.includes_name(stream_name) {
            continue;
        }
        let key = if stream_name == "stdout" {
            "offset_bytes"
        } else {
            "stderr_offset_bytes"
        };
        return Err(format!(
            "{key} must refer to a selected stream ({stream_name})."
        ));
    }

    let filter_pattern = if req.include_output == Some(false) {
        None
    } else {
        if include_output
            && req.options.tail_lines.is_some()
            && (req.offset_bytes.is_some() || req.stderr_offset_bytes.is_some())
        {
            return Err("tail_lines cannot be combined with byte offsets.".to_string());
        }
        match req.options.filter_regex.as_ref() {
            Some(pat) => Some(compile_log_pattern(
                pat,
                !req.options.case_sensitive.unwrap_or(true),
            )?),
            None => None,
        }
    };

    let target = if let Some(ref log_id) = req.log_id {
        match registry.get_log(log_id) {
            Some(log) => ReadTarget::Log(log),
            None => ReadTarget::Missing,
        }
    } else if let Some(ref job_id) = req.job_id {
        match registry.get_job(job_id) {
            Some(job) => ReadTarget::Job(job),
            None => ReadTarget::Missing,
        }
    } else {
        ReadTarget::Missing
    };

    if target.merge_stderr() {
        if req.stream == Some(StreamSelection::Stderr) {
            return Err(
                "stderr is merged into stdout. Use stream \"stdout\" or \"both\".".to_string(),
            );
        }
        if req.stderr_offset_bytes.is_some() {
            return Err(
                "stderr is merged into stdout. Use offset_bytes instead of stderr_offset_bytes."
                    .to_string(),
            );
        }
        if let Some(ref ready) = req.ready {
            validate_merged_readiness(ready)?;
        }
    }

    Ok(PreparedRead::new(target, ready_pattern, filter_pattern))
}

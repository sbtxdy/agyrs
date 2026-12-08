//! Dependency-inverted build/test output compactor hook for `exec` (`options.verify_compact`).
//!
//! `agyrs-shell` intentionally stays free of code-engine crate dependencies; the unified
//! `agyrs-app` host injects an [`agyrs_verify`]-backed [`BuildOutputCompactor`] via
//! [`crate::session::ExecutionServiceConfig::output_compactor`].

use crate::exec::{ExitSnapshot, ProcessHandle};
use crate::output::{
    CompactChannelsArgs, DigestChannelsArgs, compact_channels_to_budget, digest_channels_to_budget,
    shrink_digest_with, shrink_verify_summary_with,
};
use crate::session::foreground_result::CompletedResultContext;
use crate::session::outcomes::ExecOutcome;
use crate::shared::present::compact_wire_len;

/// Apply host-injected build/test output compaction onto `outcome`.
///
/// Returns `true` when compaction produced `outcome.verify_summary` (raw `stdout`/`stderr`
/// previews are cleared while the full streams remain retained behind `log_id`).
pub(crate) fn apply_verify_compact(
    handle: &ProcessHandle,
    snapshot: &ExitSnapshot,
    ctx: &CompletedResultContext<'_>,
    outcome: &mut ExecOutcome,
) -> bool {
    let Some(compactor) = ctx.compactor else {
        outcome.warnings.push(
            "options.verify_compact requires the unified agyrs binary; returning standard preview."
                .to_string(),
        );
        return false;
    };

    let Some(summary) = compact_channels_to_budget(
        &CompactChannelsArgs {
            stdout: handle.stdout(),
            stderr: handle.stderr(),
            merge_stderr: handle.merge_stderr(),
            include_stdout: true,
            include_stderr: true,
            exit_code: Some(snapshot.exit_code),
            timed_out: snapshot.timed_out,
            cwd: &ctx.admitted.cwd,
            compactor,
            screen_budget: ctx.compact_screen_budget(),
            encoding: None,
        },
        |cand| {
            let mut probe = outcome.clone();
            probe.stdout.clear();
            probe.stderr.clear();
            probe.stdout_tail = None;
            probe.stderr_tail = None;
            probe.verify_summary = Some(cand.to_string());
            compact_wire_len(&probe.into_value(), false)
        },
    ) else {
        return false;
    };

    outcome.stdout.clear();
    outcome.stderr.clear();
    outcome.stdout_tail = None;
    outcome.stderr_tail = None;
    outcome.verify_summary = Some(summary);
    true
}

/// Secondary safety trim for `outcome.verify_summary` after `log_id`/`read_hint`/`hint`
/// fields have been attached, ensuring single-command compact envelopes stay <= `budget`.
pub(super) fn shrink_verify_summary_to_budget(outcome: &mut ExecOutcome, budget: usize) {
    let Some(summary) = outcome.verify_summary.clone() else {
        return;
    };
    let adjusted = shrink_verify_summary_with(&summary, budget, |cand| {
        let mut probe = outcome.clone();
        probe.verify_summary = cand.map(str::to_string);
        compact_wire_len(&probe.into_value(), false)
    });
    if let Some(next) = adjusted {
        outcome.verify_summary = next;
        outcome.truncated = true;
    }
}

/// Apply structured `options.digest` onto `outcome`, clearing raw inline streams while retaining `log_id`.
pub(crate) fn apply_output_digest(
    handle: &ProcessHandle,
    ctx: &CompletedResultContext<'_>,
    outcome: &mut ExecOutcome,
) -> bool {
    let Some(summary) = digest_channels_to_budget(
        &DigestChannelsArgs {
            stdout: handle.stdout(),
            stderr: handle.stderr(),
            merge_stderr: handle.merge_stderr(),
            include_stdout: true,
            include_stderr: true,
            strip_ansi: ctx.req.options.effective_strip_ansi(),
            screen_budget: ctx.compact_screen_budget(),
            encoding: ctx.req.options.encoding,
        },
        |cand| {
            let mut probe = outcome.clone();
            probe.stdout.clear();
            probe.stderr.clear();
            probe.stdout_tail = None;
            probe.stderr_tail = None;
            probe.digest = Some(cand.to_string());
            compact_wire_len(&probe.into_value(), false)
        },
    ) else {
        return false;
    };

    outcome.stdout.clear();
    outcome.stderr.clear();
    outcome.stdout_tail = None;
    outcome.stderr_tail = None;
    outcome.digest = Some(summary);
    true
}

/// Secondary safety trim for `outcome.digest` after `log_id`/`read_hint` fields are attached.
pub(super) fn shrink_digest_to_budget(outcome: &mut ExecOutcome, budget: usize) {
    let Some(summary) = outcome.digest.clone() else {
        return;
    };
    let adjusted = shrink_digest_with(&summary, budget, |cand| {
        let mut probe = outcome.clone();
        probe.digest = cand.map(str::to_string);
        compact_wire_len(&probe.into_value(), false)
    });
    if let Some(next) = adjusted {
        outcome.digest = next;
        outcome.truncated = true;
    }
}

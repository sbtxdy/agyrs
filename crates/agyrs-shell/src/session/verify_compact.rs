//! Dependency-inverted build/test output compactor hook for `exec` (`options.verify_compact`).
//!
//! `agyrs-shell` intentionally stays free of code-engine crate dependencies; the unified
//! `agyrs-app` host injects an [`agyrs_verify`]-backed [`BuildOutputCompactor`] via
//! [`crate::session::ExecutionServiceConfig::output_compactor`].

use crate::exec::{ExitSnapshot, ProcessHandle};
use crate::output::{
    CompactChannelsArgs, DigestChannelsArgs, MISSING_COMPACTOR_WARN, compact_channels_to_budget,
    digest_channels_to_budget, shrink_summary_with,
};
use crate::session::foreground_result::CompletedResultContext;
use crate::session::outcomes::ExecOutcome;
use crate::shared::present::compact_wire_len;

/// Which compacted summary field replaced raw `stdout`/`stderr` previews on an [`ExecOutcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SummaryKind {
    VerifySummary,
    Digest,
}

impl SummaryKind {
    fn slot(self, outcome: &mut ExecOutcome) -> &mut Option<String> {
        match self {
            Self::VerifySummary => &mut outcome.verify_summary,
            Self::Digest => &mut outcome.digest,
        }
    }
}

fn clear_raw_previews(outcome: &mut ExecOutcome) {
    outcome.stdout.clear();
    outcome.stderr.clear();
    outcome.stdout_tail = None;
    outcome.stderr_tail = None;
}

fn probe_summary_wire_len(
    outcome: &ExecOutcome,
    kind: SummaryKind,
    clear_raw: bool,
    cand: Option<&str>,
) -> usize {
    let mut probe = outcome.clone();
    if clear_raw {
        clear_raw_previews(&mut probe);
    }
    *kind.slot(&mut probe) = cand.map(str::to_string);
    compact_wire_len(&probe.into_value(), false)
}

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
        outcome.warnings.push(MISSING_COMPACTOR_WARN.to_string());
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
        |cand| probe_summary_wire_len(outcome, SummaryKind::VerifySummary, true, Some(cand)),
    ) else {
        return false;
    };

    clear_raw_previews(outcome);
    outcome.verify_summary = Some(summary);
    true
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
        |cand| probe_summary_wire_len(outcome, SummaryKind::Digest, true, Some(cand)),
    ) else {
        return false;
    };

    clear_raw_previews(outcome);
    outcome.digest = Some(summary);
    true
}

/// Secondary safety trim for `outcome.verify_summary` or `outcome.digest` after
/// `log_id`/`read_hint`/`hint` fields are attached, ensuring compact envelopes stay `<= budget`.
pub(super) fn shrink_summary_to_budget(
    outcome: &mut ExecOutcome,
    kind: SummaryKind,
    budget: usize,
) {
    let Some(summary) = kind.slot(outcome).clone() else {
        return;
    };
    let adjusted = shrink_summary_with(&summary, budget, |cand| {
        probe_summary_wire_len(outcome, kind, false, cand)
    });
    if let Some(next) = adjusted {
        *kind.slot(outcome) = next;
        outcome.truncated = true;
    }
}

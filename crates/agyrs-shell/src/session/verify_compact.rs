//! Dependency-inverted build/test output compactor hook for `exec` (`options.verify_compact`).
//!
//! `agyrs-shell` intentionally stays free of code-engine crate dependencies; the unified
//! `agyrs-app` host injects an [`agyrs_verify`]-backed [`BuildOutputCompactor`] via
//! [`crate::session::ExecutionServiceConfig::output_compactor`].

mod auto;

use crate::exec::{ExitSnapshot, ProcessHandle, VerifyCompact};
use crate::output::{
    CompactChannelsArgs, DigestChannelsArgs, MISSING_COMPACTOR_WARN, compact_channels_to_budget_if,
    digest_channels_to_budget, shrink_summary_with,
};
use crate::session::foreground_result::CompletedResultContext;
use crate::session::outcomes::ExecOutcome;
use crate::shared::present::compact_wire_len;

/// Reject structured payloads before replacing previews or describing an omitted region.
/// Inspect an ANSI-free prefix. Package status lines in Go use tabs too.
pub(super) fn looks_machine_readable(text: &str) -> bool {
    let mut lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    is_structured_record(first)
        || lines.next().is_some_and(|second| {
            !first.starts_with("test result:")
                && !first.starts_with("diff --git ")
                && !auto::Runner::Go.is_marker(first)
                && table_separator(first).is_some_and(|sep| second.contains(sep))
        })
}

fn is_structured_record(line: &str) -> bool {
    let line = line.trim_start_matches('\u{feff}');
    line.starts_with(['{', '"'])
        || line.starts_with("<?xml")
        || line.starts_with("<testsuite")
        || line.contains('\0')
        || line.strip_prefix('[').is_some_and(|tail| {
            let value = tail.trim_start();
            value.is_empty()
                || value.starts_with(['{', '"', '[', ']', '-'])
                || value.starts_with(|c: char| c.is_ascii_digit())
                || ["true", "false", "null"]
                    .iter()
                    .any(|s| value.starts_with(s))
        })
}

fn table_separator(line: &str) -> Option<char> {
    let index = line.find([',', '\t', ';'])?;
    // A pair of progress lines such as mbx[...], or compiler diagnostics with
    // locations and punctuation, is not a table of field names.
    let first = line[..index].trim();
    (!first.is_empty() && !first.contains(['[', ']', ':']) && index + 1 < line.len())
        .then_some(line.as_bytes()[index] as char)
}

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
    let mode = ctx
        .req
        .options
        .verify_compact
        .unwrap_or(VerifyCompact::Auto);
    let failed = snapshot.exit_code != 0
        || snapshot.kill_failed
        || snapshot.timed_out
        || snapshot.killed_by.is_some();
    if mode != VerifyCompact::Auto && !mode.applies(failed) {
        return false;
    }
    let Some(compactor) = ctx.compactor else {
        if ctx.req.options.verify_compact.is_some() {
            outcome.warnings.push(MISSING_COMPACTOR_WARN.to_string());
        }
        return false;
    };
    let runner = if mode == VerifyCompact::Auto {
        let Some(runner) = auto::Runner::for_preview(ctx, handle, snapshot) else {
            return false;
        };
        Some(runner)
    } else {
        None
    };

    let Some(summary) = compact_channels_to_budget_if(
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
        |out, err| runner.is_none_or(|runner| runner.matches(out, err)),
        |cand| probe_summary_wire_len(outcome, SummaryKind::VerifySummary, true, Some(cand)),
    ) else {
        return false;
    };

    if runner.is_some() {
        // Allow for the log handle, read hint and envelope before replacing useful text.
        let raw_bytes = handle
            .stdout()
            .total_bytes()
            .saturating_add(handle.stderr().total_bytes());
        if summary.len() as u64 + 384 >= raw_bytes
            || ctx
                .req
                .options
                .max_output_bytes
                .is_some_and(|cap| summary.len() > cap)
        {
            return false;
        }
    }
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

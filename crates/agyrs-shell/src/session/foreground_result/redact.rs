//! Output-boundary secret redaction for foreground completion and handoff results.

use crate::audit::redact_output_text;
use crate::session::outcomes::ExecOutcome;
use crate::shared::settings::is_redact_output_enabled;

pub(in crate::session) fn redact_exec_outcome(outcome: &mut ExecOutcome, extra_secrets: &[String]) {
    if !is_redact_output_enabled() {
        return;
    }
    if !outcome.stdout.is_empty() {
        outcome.stdout = redact_output_text(&outcome.stdout, extra_secrets);
    }
    if !outcome.stderr.is_empty() {
        outcome.stderr = redact_output_text(&outcome.stderr, extra_secrets);
    }
    for slot in [
        &mut outcome.stdout_tail,
        &mut outcome.stderr_tail,
        &mut outcome.verify_summary,
        &mut outcome.digest,
        &mut outcome.hint,
    ] {
        if let Some(text) = slot.as_mut()
            && !text.is_empty()
        {
            *text = redact_output_text(text, extra_secrets);
        }
    }
}

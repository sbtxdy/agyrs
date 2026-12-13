//! Handoff hint assembly combining kill-failure recovery, silence/lock diagnostics,
//! foreground-budget guidance, and bounded active process-tree summaries.

use crate::exec::ProcessHandle;
use crate::output::SilenceDiagnosis;
use crate::shared::tools::ReachableExits;
use serde_json::json;

pub(super) struct HandoffHintArgs<'a> {
    pub handle: &'a ProcessHandle,
    pub job_id: &'a str,
    pub requested_timeout_ms: u64,
    pub timeout_ms: u64,
    pub foreground_wait_ms: u64,
    pub still_running: bool,
    pub cancelled: bool,
    pub kill_failed: bool,
    pub reachable_exits: ReachableExits,
    pub silence_diag: Option<SilenceDiagnosis>,
    pub verify_compact: bool,
}

pub(super) fn build_handoff_hint(args: HandoffHintArgs<'_>) -> String {
    let wait_call = format!("job_wait {}", json!({ "job_id": args.job_id }));
    let read_call = format!("log_read {}", json!({ "job_id": args.job_id }));
    let exits = args.reachable_exits;

    let mut hint = if args.kill_failed {
        let mut actions = Vec::new();
        if exits.log_read {
            actions.push("read it with log_read");
        }
        if exits.job_kill {
            actions.push("retry job_kill");
        }
        let follow_up = if actions.is_empty() {
            "stop the process by its pid".to_string()
        } else {
            format!("{}, or stop the process by its pid", actions.join(" and "))
        };
        format!(
            "the command outlived its {}ms timeout_ms, but the tree kill could not stop it (kill_failed: true), so it keeps running as {}. Its process may still be alive: {follow_up}.",
            args.requested_timeout_ms, args.job_id
        )
    } else if let Some(diag) = args.silence_diag {
        let action = if exits.log_read {
            format!("Check subsequent output with {read_call}.")
        } else if exits.job_wait {
            format!("Continue with {wait_call}.")
        } else {
            format!("Use job_id {}.", args.job_id)
        };
        format!("{} {action}", diag.hint)
    } else {
        let trigger = if args.cancelled {
            "The request was cancelled".to_string()
        } else {
            format!("Foreground wait reached {}ms", args.foreground_wait_ms)
        };
        if args.still_running {
            let lifetime = if args.timeout_ms > 0 {
                format!(" Job lifetime is {}ms from launch.", args.timeout_ms)
            } else {
                " Job has no time limit.".to_string()
            };
            let wait_clause = if exits.job_wait {
                format!(" Wait for completion with {wait_call} instead of rerunning.")
            } else {
                String::new()
            };
            let tail_clause = match (exits.log_read, exits.job_kill) {
                (true, true) => " Inspect with log_read or stop with job_kill.".to_string(),
                (true, false) => " Inspect with log_read.".to_string(),
                (false, true) => " Stop with job_kill.".to_string(),
                (false, false) => format!(" Track via job_id {}.", args.job_id),
            };
            let verify_clause = if args.verify_compact {
                " Final output will use verify_compact."
            } else {
                ""
            };
            format!(
                "{trigger}; the command is still running in the background.{wait_clause}{lifetime}{tail_clause}{verify_clause}"
            )
        } else if exits.log_read {
            let verify_clause = if args.verify_compact {
                " (verify_compact applies)"
            } else {
                ""
            };
            format!(
                "{trigger}, and the command has since finished. Read the final result with {read_call}{verify_clause}."
            )
        } else {
            format!(
                "{trigger}, and the command has since finished (job_id: {}).",
                args.job_id
            )
        }
    };

    if args.still_running
        && !args.kill_failed
        && let Some(tree) = args.handle.active_process_tree_summary()
    {
        hint.push(' ');
        hint.push_str(&tree);
        hint.push('.');
    }
    hint
}

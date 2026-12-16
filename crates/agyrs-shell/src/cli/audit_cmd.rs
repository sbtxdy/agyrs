//! `agyrs audit` query and `agyrs audit clean` spill housekeeping commands.

use crate::audit::{AuditFilter, AuditRecord, audit_file_path, parse_iso_bound, query_audit};
use crate::output::{clean_spill_dir, clean_spill_dir_at};
use crate::shared::preview::clip_utf16;
use clap::Args;
use serde_json::json;
use std::path::Path;

const DEFAULT_AUDIT_LIMIT: usize = 20;
const MAX_AUDIT_LIMIT: usize = 1_000_000;
const SUMMARY_CMD_MAX_CHARS: usize = 120;

/// CLI arguments for `agyrs audit` query mode.
#[derive(Debug, Clone, Default, Args)]
pub struct AuditQueryArgs {
    /// Show all retained events for one exact audit ID (mutually exclusive with filters)
    #[arg(long, value_name = "AUDIT_ID")]
    pub id: Option<String>,
    /// Maximum number of most-recent matching records to show (default: 20)
    #[arg(short = 'n', long, value_name = "N")]
    pub limit: Option<String>,
    /// Show only failed, timed-out, killed, or rejected records
    #[arg(long)]
    pub errors: bool,
    /// Filter by exact lifecycle phase name
    #[arg(long, value_name = "NAME")]
    pub phase: Option<String>,
    /// Filter by exact tool name
    #[arg(long, value_name = "NAME")]
    pub tool: Option<String>,
    /// Filter by exact job ID
    #[arg(long, value_name = "ID")]
    pub job_id: Option<String>,
    /// Include records at or after this ISO date or timestamp
    #[arg(long, value_name = "ISO")]
    pub since: Option<String>,
    /// Include records at or before this ISO date or timestamp
    #[arg(long, value_name = "ISO")]
    pub until: Option<String>,
    /// Output matching records as JSONL (one JSON object per line)
    #[arg(long)]
    pub json: bool,
}

/// Result returned by testable audit query/clean runners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditCliOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

fn parse_positive_limit(raw: &str) -> Result<usize, String> {
    let trimmed = raw.trim();
    if !trimmed.is_empty()
        && trimmed.bytes().all(|b| b.is_ascii_digit())
        && let Ok(val) = trimmed.parse::<usize>()
        && val > 0
    {
        return Ok(val.min(MAX_AUDIT_LIMIT));
    }
    Err("--limit requires a positive integer.".to_string())
}

pub(super) fn build_audit_filter(args: &AuditQueryArgs) -> Result<AuditFilter, String> {
    let id = match args.id.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("--id requires a non-empty audit ID.".to_string());
            }
            Some(trimmed.to_string())
        }
        None => None,
    };

    let explicit_limit = match args.limit.as_deref() {
        Some(raw) => Some(parse_positive_limit(raw)?),
        None => None,
    };

    if id.is_some() {
        if explicit_limit.is_some() {
            return Err("--id cannot be combined with -n or --limit.".to_string());
        }
        if args.errors
            || args.phase.is_some()
            || args.tool.is_some()
            || args.job_id.is_some()
            || args.since.is_some()
            || args.until.is_some()
        {
            return Err("--id cannot be combined with filter arguments.".to_string());
        }
    }

    let since = match args.since.as_deref() {
        Some(raw) => Some(parse_iso_bound(raw, false)?),
        None => None,
    };
    let until = match args.until.as_deref() {
        Some(raw) => Some(parse_iso_bound(raw, true)?),
        None => None,
    };
    if let (Some(s), Some(u)) = (since, until)
        && s > u
    {
        return Err("--since must be earlier than or equal to --until.".to_string());
    }

    let limit = if id.is_some() {
        0
    } else {
        explicit_limit.unwrap_or(DEFAULT_AUDIT_LIMIT)
    };

    Ok(AuditFilter {
        audit_id: id,
        errors_only: args.errors,
        phase: args.phase.clone(),
        tool: args.tool.clone(),
        job_id: args.job_id.clone(),
        since,
        until,
        limit,
    })
}

fn format_short_ts(ts: &str) -> String {
    let without_frac = ts.split('.').next().unwrap_or(ts);
    without_frac
        .replace('T', " ")
        .trim_end_matches('Z')
        .to_string()
}

fn format_summary_line(rec: &AuditRecord) -> String {
    let when = format_short_ts(&rec.ts);
    let tool = rec.tool.as_deref().unwrap_or("-");
    let outcome = match rec.exit_code {
        Some(code) => format!("exit={code}"),
        None => {
            if let Some(ref phase) = rec.phase {
                format!("phase={phase}")
            } else if let Some(ref status) = rec.status {
                format!("status={status}")
            } else {
                "event".to_string()
            }
        }
    };

    let mut parts = vec![when, tool.to_string(), outcome];
    if let Some(reason) = rec.lifecycle_reason() {
        parts.push(format!("reason={reason}"));
    }
    if let Some(ms) = rec.duration_ms {
        parts.push(format!("{ms}ms"));
    }
    if let Some(ref ec) = rec.error_code {
        parts.push(ec.clone());
    }
    if let Some(ref jid) = rec.job_id {
        parts.push(format!("job={jid}"));
    }
    if let Some(ref cmd) = rec.command {
        let first_line = cmd.lines().next().unwrap_or("").trim();
        if !first_line.is_empty() {
            parts.push(clip_utf16(first_line, SUMMARY_CMD_MAX_CHARS).0);
        }
    }
    parts.join("  ")
}

fn format_trace_lines(id: &str, rows: &[AuditRecord]) -> String {
    let mut lines = vec![format!("audit_id={id}")];
    if let Some(cmd_row) = rows
        .iter()
        .find(|r| r.command.is_some() && !r.record_truncated)
        && let Some(ref cmd) = cmd_row.command
    {
        lines.push(format!("command={cmd}"));
    }
    if let Some(cwd) = rows.iter().find_map(|r| r.cwd.as_deref()) {
        lines.push(format!("cwd={cwd}"));
    }
    for r in rows {
        let mut details = vec![r.ts.clone()];
        for (label, val) in [
            ("tool", r.tool.as_deref()),
            ("phase", r.phase.as_deref()),
            ("status", r.status.as_deref()),
            ("reason", r.lifecycle_reason()),
            ("job_id", r.job_id.as_deref()),
        ] {
            if let Some(v) = val {
                details.push(format!("{label}={v}"));
            }
        }
        if let Some(code) = r.exit_code {
            details.push(format!("exit={code}"));
        }
        if let Some(ref ec) = r.error_code {
            details.push(format!("error_code={ec}"));
        }
        if let Some(ms) = r.duration_ms {
            details.push(format!("duration_ms={ms}"));
        }
        if r.record_truncated {
            details.push("record_truncated=true".to_string());
        }
        lines.push(format!("  {}", details.join("  ")));
        for (label, path) in [
            ("stdout_log_path", r.stdout_log_path.as_deref()),
            ("stderr_log_path", r.stderr_log_path.as_deref()),
        ] {
            if let Some(p) = path {
                lines.push(format!("    {label}={p}"));
            }
        }
    }
    lines.join("\n")
}

/// Query an explicit audit file path and format stdout/stderr/exit code (testable core).
pub fn run_audit_query_at(path: &Path, args: &AuditQueryArgs) -> Result<AuditCliOutput, String> {
    let filter = build_audit_filter(args)?;
    let rows = query_audit(path, &filter)
        .map_err(|e| format!("Failed to read audit log {}: {e}", path.display()))?;

    if let Some(ref id) = filter.audit_id
        && rows.is_empty()
    {
        let msg = format!("No retained audit events for ID {id}.");
        if args.json {
            let mut stdout = super::error_json(&msg);
            stdout.push('\n');
            return Ok(AuditCliOutput {
                stdout,
                stderr: String::new(),
                exit_code: 1,
            });
        }
        return Ok(AuditCliOutput {
            stdout: String::new(),
            stderr: msg,
            exit_code: 1,
        });
    }

    if args.json {
        let mut lines = Vec::with_capacity(rows.len());
        for rec in &rows {
            if let Ok(line) = serde_json::to_string(rec) {
                lines.push(line);
            }
        }
        let stdout = if lines.is_empty() {
            String::new()
        } else {
            let mut joined = lines.join("\n");
            joined.push('\n');
            joined
        };
        return Ok(AuditCliOutput {
            stdout,
            stderr: String::new(),
            exit_code: 0,
        });
    }

    let mut out = String::new();
    out.push_str(&format!("agyrs audit  {}\n", path.display()));
    if let Some(ref id) = filter.audit_id {
        out.push_str(&format_trace_lines(id, &rows));
        out.push('\n');
    } else if rows.is_empty() {
        out.push_str("(no entries yet)\n");
    } else {
        for rec in &rows {
            out.push_str("  ");
            out.push_str(&format_summary_line(rec));
            out.push('\n');
        }
    }

    Ok(AuditCliOutput {
        stdout: out,
        stderr: String::new(),
        exit_code: 0,
    })
}

/// Clean an explicit spill directory and format stdout/stderr/exit code (testable core).
pub fn run_audit_clean_at(dir: Option<&Path>, force: bool, as_json: bool) -> AuditCliOutput {
    let report = match dir {
        Some(custom) => clean_spill_dir_at(custom, force),
        None => clean_spill_dir(force),
    };
    let ok = report.errors.is_empty();

    if as_json {
        let payload = json!({
            "ok": ok,
            "spill_dir": report.spill_dir,
            "removed": report.removed,
            "removed_bytes": report.removed_bytes,
            "total_bytes": report.total_bytes,
            "cap_bytes": report.cap_bytes,
            "errors": report.errors,
        });
        let mut stdout =
            serde_json::to_string(&payload).unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
        stdout.push('\n');
        return AuditCliOutput {
            stdout,
            stderr: String::new(),
            exit_code: if ok { 0 } else { 1 },
        };
    }

    let stdout = format!(
        "Spill files removed: {} ({} bytes freed, {} bytes remaining)\n",
        report.removed, report.removed_bytes, report.total_bytes
    );
    let stderr = report
        .errors
        .iter()
        .map(|e| format!("{} {}", e.message, e.path))
        .collect::<Vec<_>>()
        .join("\n");
    AuditCliOutput {
        stdout,
        stderr,
        exit_code: if ok { 0 } else { 1 },
    }
}

fn emit_audit_output(out: AuditCliOutput) -> i32 {
    if !out.stdout.is_empty() {
        print!("{}", out.stdout);
    }
    if !out.stderr.is_empty() {
        eprintln!("{}", out.stderr);
    }
    out.exit_code
}

/// CLI entrypoint for `agyrs audit clean`.
pub fn run_audit_clean(force: bool, as_json: bool) -> i32 {
    emit_audit_output(run_audit_clean_at(None, force, as_json))
}

/// CLI entrypoint for `agyrs audit` query mode.
pub fn run_audit_query(args: AuditQueryArgs) -> Result<i32, String> {
    let path = audit_file_path();
    Ok(emit_audit_output(run_audit_query_at(&path, &args)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("agyrs-cli-audit-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn audit_summaries_and_traces_show_fixed_handoff_reasons_only() {
        let mut rec = AuditRecord {
            phase: Some("handoff".into()),
            ..AuditRecord::now_utc()
        };
        for (reason, shown) in [
            ("mcp_cancelled", true),
            ("foreground_wait_elapsed", true),
            ("private diagnostic", false),
        ] {
            rec.reason = Some(reason.to_owned());
            let trace = format_trace_lines("test", std::slice::from_ref(&rec));
            for text in [trace, format_summary_line(&rec)] {
                assert_eq!(text.contains(&format!("reason={reason}")), shown, "{text}");
                assert!(!text.contains("private diagnostic"));
            }
        }
    }

    #[test]
    fn audit_query_jsonl_filters_id_miss_and_clean() {
        let dir = temp_dir("query");
        let file = dir.join("audit.jsonl");

        let rows = [
            AuditRecord {
                ts: "2026-10-01T10:00:00.000Z".to_string(),
                audit_id: Some("aud-1".to_string()),
                tool: Some("exec".to_string()),
                phase: Some("start".to_string()),
                shell: Some("bash".to_string()),
                command: Some("echo one".to_string()),
                ..AuditRecord::default()
            },
            AuditRecord {
                ts: "2026-10-01T10:00:01.000Z".to_string(),
                audit_id: Some("aud-1".to_string()),
                tool: Some("exec".to_string()),
                phase: Some("finish".to_string()),
                shell: Some("bash".to_string()),
                command: Some("echo one".to_string()),
                exit_code: Some(0),
                duration_ms: Some(15),
                ..AuditRecord::default()
            },
            AuditRecord {
                ts: "2026-10-01T10:05:00.000Z".to_string(),
                audit_id: Some("aud-2".to_string()),
                tool: Some("exec".to_string()),
                phase: Some("finish".to_string()),
                shell: Some("bash".to_string()),
                command: Some("false".to_string()),
                exit_code: Some(1),
                duration_ms: Some(10),
                ..AuditRecord::default()
            },
        ];
        let mut body = rows
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        body.push('\n');
        fs::write(&file, body).unwrap();

        // 1. JSONL mode outputs one line per matching record.
        let jsonl = run_audit_query_at(
            &file,
            &AuditQueryArgs {
                errors: true,
                json: true,
                ..AuditQueryArgs::default()
            },
        )
        .unwrap();
        assert_eq!(jsonl.exit_code, 0);
        let lines: Vec<&str> = jsonl.stdout.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"aud-2\""));

        // 2. Zero matches in JSONL mode outputs 0 lines and exits 0.
        let empty_jsonl = run_audit_query_at(
            &file,
            &AuditQueryArgs {
                tool: Some("job_kill".to_string()),
                json: true,
                ..AuditQueryArgs::default()
            },
        )
        .unwrap();
        assert_eq!(empty_jsonl.exit_code, 0);
        assert!(empty_jsonl.stdout.is_empty());

        // 3. `--id` hit returns full trace; miss returns exit code 1 (JSON error on stdout, text on stderr).
        let hit = run_audit_query_at(
            &file,
            &AuditQueryArgs {
                id: Some("aud-1".to_string()),
                ..AuditQueryArgs::default()
            },
        )
        .unwrap();
        assert_eq!(hit.exit_code, 0);
        assert!(hit.stdout.contains("audit_id=aud-1"));
        assert!(hit.stdout.contains("phase=start"));
        assert!(hit.stdout.contains("phase=finish"));

        let miss = run_audit_query_at(
            &file,
            &AuditQueryArgs {
                id: Some("aud-missing".to_string()),
                json: true,
                ..AuditQueryArgs::default()
            },
        )
        .unwrap();
        assert_eq!(miss.exit_code, 1);
        assert!(
            miss.stderr.is_empty(),
            "audit --json miss must emit JSON error to stdout, got stderr={}",
            miss.stderr
        );
        assert!(miss.stdout.ends_with('\n'));
        let miss_val: serde_json::Value = serde_json::from_str(miss.stdout.trim()).unwrap();
        assert_eq!(miss_val["ok"], false);
        assert!(
            miss_val["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("aud-missing")),
            "unexpected miss payload: {miss_val}"
        );

        let miss_text = run_audit_query_at(
            &file,
            &AuditQueryArgs {
                id: Some("aud-missing".to_string()),
                json: false,
                ..AuditQueryArgs::default()
            },
        )
        .unwrap();
        assert_eq!(miss_text.exit_code, 1);
        assert!(miss_text.stdout.is_empty());
        assert!(miss_text.stderr.contains("aud-missing"));

        // 4. `--id` mutually exclusive with filters and `-n`.
        assert!(
            run_audit_query_at(
                &file,
                &AuditQueryArgs {
                    id: Some("aud-1".to_string()),
                    errors: true,
                    ..AuditQueryArgs::default()
                },
            )
            .is_err()
        );
        assert!(
            run_audit_query_at(
                &file,
                &AuditQueryArgs {
                    id: Some("aud-1".to_string()),
                    limit: Some("5".to_string()),
                    ..AuditQueryArgs::default()
                },
            )
            .is_err()
        );

        // 5. `audit clean` removes dead-owner spills with `--force` and reports JSON.
        let spill_dir = dir.join("spills");
        fs::create_dir_all(&spill_dir).unwrap();
        let dead_pid = u32::MAX - 11;
        let dead_file = spill_dir.join(format!("{dead_pid}-1700000000000-abcdef01.log"));
        fs::write(&dead_file, b"old spill bytes").unwrap();

        let cleaned = run_audit_clean_at(Some(&spill_dir), true, true);
        assert_eq!(cleaned.exit_code, 0);
        let cleaned_val: serde_json::Value = serde_json::from_str(cleaned.stdout.trim()).unwrap();
        assert_eq!(cleaned_val["ok"], true);
        assert_eq!(cleaned_val["removed"], 1);
        assert!(!dead_file.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}

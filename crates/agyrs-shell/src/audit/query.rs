//! Audit log querying across active (`audit.jsonl`) and rotated (`audit.jsonl.1`) generations,
//! including strict ISO-8601 / calendar-validated time bounds.

use super::storage::{AuditRecord, prev_file_path_for};
use jiff::{Timestamp, fmt::temporal::DateTimeParser};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const TAIL_READ_CHUNK_BYTES: usize = 64 * 1024;

/// Filter specification for [`query_audit`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditFilter {
    /// When set, return all retained events matching this exact `audit_id` in append order.
    pub audit_id: Option<String>,
    /// When true, include only failed/interrupted outcomes (normal `start` and `handoff` excluded).
    pub errors_only: bool,
    pub phase: Option<String>,
    pub tool: Option<String>,
    pub job_id: Option<String>,
    pub since: Option<Timestamp>,
    pub until: Option<Timestamp>,
    /// Maximum number of most-recent matching records to return (`0` means unbounded).
    pub limit: usize,
}

const FAILURE_OUTCOMES: &[&str] = &[
    "error",
    "failed",
    "not-accepted",
    "rejected",
    "cancelled",
    "killed",
    "timeout",
    "queue-cancelled",
    "queue-timeout",
    "preflight-timeout",
    "preflight-cancelled",
    "preflight-cwd-required",
    "session-closed",
    "stop-failed",
];

fn is_ascii_digits(b: &[u8]) -> bool {
    !b.is_empty() && b.iter().all(u8::is_ascii_digit)
}

/// Strictly validates ASCII ISO-8601 structure before delegating calendar/time math to `Jiff`:
/// `YYYY-MM-DD` or `YYYY-MM-DD[Tt]HH:MM(:SS(\.D+)?)?(Z|z|[+-]HH:?MM)?`.
fn has_strict_iso_syntax(b: &[u8]) -> bool {
    if b.len() < 10
        || !is_ascii_digits(&b[0..4])
        || b[4] != b'-'
        || !is_ascii_digits(&b[5..7])
        || b[7] != b'-'
        || !is_ascii_digits(&b[8..10])
    {
        return false;
    }
    if b.len() == 10 {
        return true;
    }
    if b.len() < 16
        || !matches!(b[10], b'T' | b't')
        || !is_ascii_digits(&b[11..13])
        || b[13] != b':'
        || !is_ascii_digits(&b[14..16])
    {
        return false;
    }
    let mut pos = 16;
    if b.get(pos) == Some(&b':') {
        if b.len() < pos + 3 || !is_ascii_digits(&b[pos + 1..pos + 3]) {
            return false;
        }
        pos += 3;
        if b.get(pos) == Some(&b'.') {
            pos += 1;
            let frac_start = pos;
            while pos < b.len() && b[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos == frac_start {
                return false;
            }
        }
    }
    match &b[pos..] {
        [] | [b'Z'] | [b'z'] => true,
        [b'+' | b'-', h1, h2, m1, m2] => is_ascii_digits(&[*h1, *h2, *m1, *m2]),
        [b'+' | b'-', h1, h2, b':', m1, m2] => is_ascii_digits(&[*h1, *h2, *m1, *m2]),
        _ => false,
    }
}

/// Parse an ISO-8601 date or timestamp bound into UTC with strict calendar validation.
///
/// - Date-only `YYYY-MM-DD`: `is_until == false` yields `00:00:00.000Z`,
///   `is_until == true` yields `23:59:59.999Z`.
/// - Naive timestamp without offset (e.g. `2026-10-01T12:30:00`): interpreted as UTC.
/// - Full RFC3339 / ISO timestamp with `Z` or `±HH:MM` / `±HHMM`: converted to UTC.
fn normalize_iso_timestamp(raw: &str, is_until: bool) -> Result<String, ()> {
    let mut normalized = if raw.len() == 10 {
        if is_until {
            format!("{raw}T23:59:59.999Z")
        } else {
            format!("{raw}T00:00:00Z")
        }
    } else {
        raw.replace('t', "T").replace('z', "Z")
    };

    if normalized.len() > 19 && normalized.as_bytes()[19] == b'.' {
        let fraction_end = normalized[20..]
            .find(|ch: char| !ch.is_ascii_digit())
            .map_or(normalized.len(), |offset| 20 + offset);
        if fraction_end - 20 > 9 {
            normalized.replace_range(29..fraction_end, "");
        }
    }

    let offset_pos = normalized[16..].rfind(['+', '-']).map(|pos| pos + 16);
    if let Some(offset_pos) = offset_pos {
        let offset = &normalized[offset_pos + 1..];
        let (hours, minutes) = match offset.as_bytes() {
            [h1, h2, m1, m2] if is_ascii_digits(&[*h1, *h2, *m1, *m2]) => (
                i16::from(*h1 - b'0') * 10 + i16::from(*h2 - b'0'),
                i16::from(*m1 - b'0') * 10 + i16::from(*m2 - b'0'),
            ),
            [h1, h2, b':', m1, m2] if is_ascii_digits(&[*h1, *h2, *m1, *m2]) => (
                i16::from(*h1 - b'0') * 10 + i16::from(*h2 - b'0'),
                i16::from(*m1 - b'0') * 10 + i16::from(*m2 - b'0'),
            ),
            _ => return Err(()),
        };
        if hours > 23 || minutes > 59 {
            return Err(());
        }
        if offset.len() == 4 {
            normalized.insert(offset_pos + 3, ':');
        }
    } else if !normalized.ends_with('Z') {
        normalized.push('Z');
    }
    Ok(normalized)
}

/// Parse an ISO-8601 date or timestamp bound into UTC.
///
/// Date-only bounds select midnight or the last millisecond of the day. Naive
/// timestamps are interpreted as UTC. Numeric offsets are converted to UTC.
/// Fractional digits beyond nanosecond precision are truncated for compatibility.
pub fn parse_iso_bound(raw: &str, is_until: bool) -> Result<Timestamp, String> {
    let err =
        || format!("invalid ISO date/timestamp '{raw}': expected YYYY-MM-DD or RFC3339 timestamp");
    let trimmed = raw.trim();
    if !has_strict_iso_syntax(trimmed.as_bytes()) {
        return Err(err());
    }
    DateTimeParser::new()
        .parse_timestamp(normalize_iso_timestamp(trimmed, is_until).map_err(|_| err())?)
        .map_err(|_| err())
}

/// Returns `true` when `record` represents a failed, timed-out, killed or rejected execution.
///
/// Normal lifecycle events (`start`, `handoff`, successful `finish` with exit code 0) return `false`.
pub fn is_failure_record(record: &AuditRecord) -> bool {
    if record.exit_code.is_some_and(|code| code != 0) {
        return true;
    }
    if record.error_code.as_deref().is_some_and(|s| !s.is_empty()) {
        return true;
    }
    if record
        .phase
        .as_deref()
        .is_some_and(|p| FAILURE_OUTCOMES.contains(&p))
    {
        return true;
    }
    record
        .status
        .as_deref()
        .is_some_and(|s| FAILURE_OUTCOMES.contains(&s))
}

fn validate_audit_file_kind(path: &Path) -> io::Result<Option<u64>> {
    match fs::metadata(path) {
        Ok(meta) if !meta.is_file() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected an audit log file at {}", path.display()),
        )),
        Ok(meta) => Ok(Some(meta.len())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Fast byte-level prefilter for ASCII literal filter fields before running `serde_json`.
/// Falls back to full JSON parsing whenever the line contains `\u` Unicode escapes.
fn line_may_match_filter(line: &[u8], filter: &AuditFilter) -> bool {
    let has_u_escape = memchr::memmem::find(line, b"\\u").is_some();
    if has_u_escape {
        return true;
    }
    let check_literal = |val: &str| -> bool {
        if val.is_empty() || val.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') {
            return true;
        }
        memchr::memmem::find(line, val.as_bytes()).is_some()
    };
    if let Some(ref id) = filter.audit_id {
        return check_literal(id);
    }
    if let Some(ref phase) = filter.phase
        && !check_literal(phase)
    {
        return false;
    }
    if let Some(ref tool) = filter.tool
        && !check_literal(tool)
    {
        return false;
    }
    if let Some(ref job_id) = filter.job_id
        && !check_literal(job_id)
    {
        return false;
    }
    true
}

fn parse_and_match_line(raw_line: &[u8], filter: &AuditFilter) -> Option<AuditRecord> {
    let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
    if trimmed.is_empty() || !line_may_match_filter(trimmed, filter) {
        return None;
    }
    let text = String::from_utf8_lossy(trimmed);
    let rec = serde_json::from_str::<AuditRecord>(&text).ok()?;
    record_matches_filter(&rec, filter).then_some(rec)
}

/// Read complete LF-terminated JSONL records from a single audit file in append order,
/// filtering eagerly with byte prefilters.
fn read_matching_records_forward(
    path: &Path,
    filter: &AuditFilter,
    out: &mut Vec<AuditRecord>,
) -> io::Result<()> {
    if validate_audit_file_kind(path)?.is_none() {
        return Ok(());
    }
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let Some(last_nl) = memchr::memrchr(b'\n', &bytes) else {
        return Ok(());
    };
    let complete = &bytes[..=last_nl];
    let mut pos = 0usize;
    while pos < complete.len() {
        let nl = memchr::memchr(b'\n', &complete[pos..]).map_or(complete.len(), |r| pos + r);
        if let Some(rec) = parse_and_match_line(&complete[pos..nl], filter) {
            out.push(rec);
        }
        pos = nl + 1;
    }
    Ok(())
}

/// Scan a single audit file backward in 64 KiB chunks from its last complete LF-terminated line,
/// pushing matching records (newest-first) into `rev_out` until `limit` records are collected.
fn read_matching_records_reverse(
    path: &Path,
    filter: &AuditFilter,
    limit: usize,
    rev_out: &mut Vec<AuditRecord>,
) -> io::Result<()> {
    let Some(file_len) = validate_audit_file_kind(path)? else {
        return Ok(());
    };
    if file_len == 0 || rev_out.len() >= limit {
        return Ok(());
    }
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let mut remaining = file_len;
    let mut buf = vec![0u8; TAIL_READ_CHUNK_BYTES];
    let mut carry: Vec<u8> = Vec::new();
    let mut saw_trailing_nl = false;

    while remaining > 0 && rev_out.len() < limit {
        let to_read = remaining.min(TAIL_READ_CHUNK_BYTES as u64) as usize;
        remaining -= to_read as u64;
        file.seek(SeekFrom::Start(remaining))?;
        file.read_exact(&mut buf[..to_read])?;

        let chunk = &buf[..to_read];
        let mut end = to_read;
        if !saw_trailing_nl {
            let Some(last_nl) = memchr::memrchr(b'\n', chunk) else {
                // Entire trailing fragment has no LF yet; discard incomplete tail.
                continue;
            };
            saw_trailing_nl = true;
            end = last_nl;
        }

        let mut cur = end;
        while cur > 0 && rev_out.len() < limit {
            if let Some(nl) = memchr::memrchr(b'\n', &chunk[..cur]) {
                let seg = &chunk[nl + 1..cur];
                if carry.is_empty() {
                    if let Some(rec) = parse_and_match_line(seg, filter) {
                        rev_out.push(rec);
                    }
                } else {
                    let mut full = Vec::with_capacity(seg.len() + carry.len());
                    full.extend_from_slice(seg);
                    full.extend_from_slice(&carry);
                    carry.clear();
                    if let Some(rec) = parse_and_match_line(&full, filter) {
                        rev_out.push(rec);
                    }
                }
                cur = nl;
            } else {
                // Prepend `chunk[..cur]` ahead of `carry` for the line spanning into the earlier chunk.
                if carry.is_empty() {
                    carry.extend_from_slice(&chunk[..cur]);
                } else {
                    let mut merged = Vec::with_capacity(cur + carry.len());
                    merged.extend_from_slice(&chunk[..cur]);
                    merged.extend_from_slice(&carry);
                    carry = merged;
                }
                break;
            }
        }
    }

    if saw_trailing_nl
        && !carry.is_empty()
        && rev_out.len() < limit
        && let Some(rec) = parse_and_match_line(&carry, filter)
    {
        rev_out.push(rec);
    }
    Ok(())
}

fn record_matches_filter(record: &AuditRecord, filter: &AuditFilter) -> bool {
    if let Some(ref target_id) = filter.audit_id {
        return record.audit_id.as_deref() == Some(target_id.as_str());
    }
    if filter.errors_only && !is_failure_record(record) {
        return false;
    }
    if let Some(ref phase) = filter.phase
        && record.phase.as_deref() != Some(phase.as_str())
    {
        return false;
    }
    if let Some(ref tool) = filter.tool
        && record.tool.as_deref() != Some(tool.as_str())
    {
        return false;
    }
    if let Some(ref job_id) = filter.job_id
        && record.job_id.as_deref() != Some(job_id.as_str())
    {
        return false;
    }
    if filter.since.is_some() || filter.until.is_some() {
        let Ok(ts) = parse_iso_bound(&record.ts, false) else {
            return false;
        };
        if let Some(since) = filter.since
            && ts < since
        {
            return false;
        }
        if let Some(until) = filter.until
            && ts > until
        {
            return false;
        }
    }
    true
}

/// Query audit records across `<path>.1` (`audit.jsonl.1`) and `<path>` (`audit.jsonl`),
/// returning matching entries in chronological append order (oldest first).
///
/// - When `filter.audit_id` is `Some`, returns all exact matches across both generations.
/// - Otherwise applies all filter predicates and keeps the most recent `filter.limit` matches
///   (or all matches if `filter.limit == 0`).
pub fn query_audit(path: &Path, filter: &AuditFilter) -> io::Result<Vec<AuditRecord>> {
    let prev_path = prev_file_path_for(path);

    if filter.audit_id.is_none() && filter.limit > 0 {
        // Validate both file kinds upfront to preserve exact error semantics for directories.
        let _ = validate_audit_file_kind(&prev_path)?;
        let _ = validate_audit_file_kind(path)?;

        let mut rev_matched = Vec::with_capacity(filter.limit.min(256));
        read_matching_records_reverse(path, filter, filter.limit, &mut rev_matched)?;
        if rev_matched.len() < filter.limit {
            read_matching_records_reverse(&prev_path, filter, filter.limit, &mut rev_matched)?;
        }
        rev_matched.reverse();
        return Ok(rev_matched);
    }

    let mut matched = Vec::new();
    read_matching_records_forward(&prev_path, filter, &mut matched)?;
    read_matching_records_forward(path, filter, &mut matched)?;
    Ok(matched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_query_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agyrs-query-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn rec(
        ts: &str,
        audit_id: &str,
        tool: &str,
        phase: &str,
        exit_code: Option<i32>,
        error_code: Option<&str>,
        job_id: Option<&str>,
    ) -> AuditRecord {
        AuditRecord {
            ts: ts.to_string(),
            audit_id: Some(audit_id.to_string()),
            tool: Some(tool.to_string()),
            phase: Some(phase.to_string()),
            exit_code,
            error_code: error_code.map(str::to_string),
            job_id: job_id.map(str::to_string),
            ..AuditRecord::default()
        }
    }

    #[test]
    fn parses_iso_bounds_and_rejects_invalid_calendar_dates() {
        let since = parse_iso_bound("2026-10-01", false).unwrap();
        assert_eq!(since.to_string(), "2026-10-01T00:00:00Z");

        let until = parse_iso_bound("2026-10-01", true).unwrap();
        assert_eq!(format!("{until:.3}"), "2026-10-01T23:59:59.999Z");

        let naive = parse_iso_bound("2026-10-01T08:15:30", false).unwrap();
        assert_eq!(naive.to_string(), "2026-10-01T08:15:30Z");

        let with_tz = parse_iso_bound("2026-10-01T08:00:00+08:00", false).unwrap();
        assert_eq!(with_tz.to_string(), "2026-10-01T00:00:00Z");

        let compact_tz = parse_iso_bound("2026-10-01T08:00:00+0800", false).unwrap();
        assert_eq!(compact_tz.to_string(), "2026-10-01T00:00:00Z");

        let lower_t_z = parse_iso_bound("2026-10-01t08:15:30.25z", false).unwrap();
        assert_eq!(format!("{lower_t_z:.3}"), "2026-10-01T08:15:30.250Z");

        let no_sec_naive = parse_iso_bound("2026-10-01t08:15", false).unwrap();
        assert_eq!(no_sec_naive.to_string(), "2026-10-01T08:15:00Z");

        let no_sec_tz = parse_iso_bound("2026-10-01T08:00+0800", false).unwrap();
        assert_eq!(no_sec_tz.to_string(), "2026-10-01T00:00:00Z");

        let no_sec_z = parse_iso_bound("2026-10-01T08:00Z", false).unwrap();
        assert_eq!(no_sec_z.to_string(), "2026-10-01T08:00:00Z");

        let utc_z = parse_iso_bound("2026-10-01T08:00:00Z", false).unwrap();
        assert_eq!(utc_z.to_string(), "2026-10-01T08:00:00Z");

        let leap_ok = parse_iso_bound("2024-02-29", false).unwrap();
        assert_eq!(leap_ok.to_string(), "2024-02-29T00:00:00Z");

        // Invalid calendar dates and malformed / relaxed strings
        assert!(parse_iso_bound("2026-02-29", false).is_err());
        assert!(parse_iso_bound("2026-04-31", false).is_err());
        assert!(parse_iso_bound("2026-13-01", false).is_err());
        assert!(parse_iso_bound("2026-10-01T25:00:00Z", false).is_err());
        assert!(parse_iso_bound("2026-10-01T08:00:00+25:00", false).is_err());
        assert!(parse_iso_bound("2026-1-1", false).is_err());
        assert!(parse_iso_bound("2026-1-1T08:00:00Z", false).is_err());
        assert!(parse_iso_bound("2026-10-01T8:5:00Z", false).is_err());
        assert!(parse_iso_bound("2026- 1- 1", false).is_err());
        assert!(parse_iso_bound("2026-10-01 08:00:00Z", false).is_err());
        assert!(parse_iso_bound("2026-10-01T08:00:00+08", false).is_err());
        assert!(parse_iso_bound("2026-10-01T08:15.5Z", false).is_err());
        assert!(parse_iso_bound("2026-10-01T08:15:30.Z", false).is_err());
        assert!(parse_iso_bound("not-a-date", false).is_err());
    }

    #[test]
    fn preserves_nanoseconds_and_truncates_excess_fractional_digits() {
        let value = parse_iso_bound("2026-10-01T08:15:30.123456789987+01:30", false).unwrap();
        assert_eq!(format!("{value:.9}"), "2026-10-01T06:45:30.123456789Z");

        let within_precision =
            parse_iso_bound("2026-10-01T08:15:30.123456789+0130", false).unwrap();
        assert_eq!(value, within_precision);
    }

    #[test]
    fn queries_across_rotated_generations_filters_and_excludes_start_handoff_from_errors() {
        let dir = temp_query_dir("cross-gen");
        let current = dir.join("audit.jsonl");
        let prev = prev_file_path_for(&current);

        let prev_records = [
            rec(
                "2026-10-01T01:00:00.000Z",
                "id-1",
                "exec",
                "start",
                None,
                None,
                None,
            ),
            rec(
                "2026-10-01T01:00:05.000Z",
                "id-1",
                "exec",
                "handoff",
                None,
                None,
                Some("job-1"),
            ),
            rec(
                "2026-10-01T02:00:00.000Z",
                "id-2",
                "exec",
                "finish",
                Some(0),
                None,
                None,
            ),
        ];
        let mut prev_body = prev_records
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>()
            .join("\r\n");
        prev_body.push_str("\r\n");
        fs::write(&prev, prev_body).unwrap();

        let cur_records = [
            rec(
                "2026-10-01T03:00:00.000Z",
                "id-1",
                "job_wait",
                "finish",
                Some(2),
                None,
                Some("job-1"),
            ),
            rec(
                "2026-10-01T23:59:59.999Z",
                "id-3",
                "exec",
                "error",
                Some(-1),
                Some("INVALID_CWD"),
                None,
            ),
            rec(
                "2026-10-02T00:00:00.000Z",
                "id-4",
                "exec",
                "finish",
                Some(0),
                None,
                None,
            ),
        ];
        let mut cur_body = cur_records
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        // Append an unterminated trailing fragment to verify it is ignored.
        cur_body.push_str("\n{\"ts\":\"2026-10-02T00:00:01Z\",\"audit_id\":\"partial\"");
        fs::write(&current, cur_body).unwrap();

        // 1. Exact audit_id returns all events across both generations in append order.
        let by_id = query_audit(
            &current,
            &AuditFilter {
                audit_id: Some("id-1".to_string()),
                ..AuditFilter::default()
            },
        )
        .unwrap();
        let phases: Vec<&str> = by_id.iter().filter_map(|r| r.phase.as_deref()).collect();
        assert_eq!(phases, ["start", "handoff", "finish"]);

        // 2. errors_only excludes normal `start`, `handoff`, and exit_code 0 `finish`.
        let errs = query_audit(
            &current,
            &AuditFilter {
                errors_only: true,
                limit: 10,
                ..AuditFilter::default()
            },
        )
        .unwrap();
        let err_ids: Vec<&str> = errs.iter().filter_map(|r| r.audit_id.as_deref()).collect();
        assert_eq!(err_ids, ["id-1", "id-3"]);

        // 3. Date-only UTC range includes 23:59:59.999Z and excludes next day 00:00:00Z.
        let oct1 = query_audit(
            &current,
            &AuditFilter {
                since: Some(parse_iso_bound("2026-10-01", false).unwrap()),
                until: Some(parse_iso_bound("2026-10-01", true).unwrap()),
                tool: Some("exec".to_string()),
                limit: 10,
                ..AuditFilter::default()
            },
        )
        .unwrap();
        let oct1_ids: Vec<&str> = oct1.iter().filter_map(|r| r.audit_id.as_deref()).collect();
        assert_eq!(oct1_ids, ["id-1", "id-1", "id-2", "id-3"]);

        // 4. Limit returns the most recent N matches in append order.
        let last_two = query_audit(
            &current,
            &AuditFilter {
                limit: 2,
                ..AuditFilter::default()
            },
        )
        .unwrap();
        let last_ids: Vec<&str> = last_two
            .iter()
            .filter_map(|r| r.audit_id.as_deref())
            .collect();
        assert_eq!(last_ids, ["id-3", "id-4"]);

        // 5. Filter by job_id and phase.
        let by_job = query_audit(
            &current,
            &AuditFilter {
                job_id: Some("job-1".to_string()),
                phase: Some("finish".to_string()),
                limit: 10,
                ..AuditFilter::default()
            },
        )
        .unwrap();
        assert_eq!(by_job.len(), 1);
        assert_eq!(by_job[0].exit_code, Some(2));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reverse_tail_query_spans_multiple_chunks_and_unicode_escapes() {
        let dir = temp_query_dir("reverse-multi-chunk");
        let current = dir.join("audit.jsonl");
        let prev = prev_file_path_for(&current);

        let mut prev_body = String::new();
        for i in 0..40 {
            prev_body.push_str(&format!(
                "{{\"ts\":\"2025-10-01T00:00:{i:02}Z\",\"audit_id\":\"prev-{i}\",\"phase\":\"finish\",\"tool\":\"exec\",\"command\":\"{}\"}}\n",
                "p".repeat(200)
            ));
        }
        fs::write(&prev, prev_body).unwrap();

        let mut cur_body = String::new();
        for i in 0..450 {
            // > 90 KiB so reverse reader must cross the 64 KiB chunk boundary.
            cur_body.push_str(&format!(
                "{{\"ts\":\"2025-10-02T00:00:00Z\",\"audit_id\":\"cur-{i}\",\"phase\":\"finish\",\"tool\":\"log_read\",\"command\":\"{}\"}}\n",
                "c".repeat(220)
            ));
        }
        // Unicode-escaped tool name ("exec") + trailing unterminated fragment.
        cur_body.push_str(
            "{\"ts\":\"2025-10-02T01:00:00Z\",\"audit_id\":\"u-exec\",\"phase\":\"finish\",\"tool\":\"\\u0065xec\"}\n{\"partial\":",
        );
        fs::write(&current, cur_body).unwrap();

        // Must find `u-exec` in `current` plus the last 2 `exec` records from `prev`, in chronological order.
        let got = query_audit(
            &current,
            &AuditFilter {
                tool: Some("exec".to_string()),
                limit: 3,
                ..AuditFilter::default()
            },
        )
        .unwrap();
        let ids: Vec<&str> = got.iter().filter_map(|r| r.audit_id.as_deref()).collect();
        assert_eq!(ids, ["prev-38", "prev-39", "u-exec"]);

        // Recent 5 across `current` crossing 64 KiB boundary cleanly.
        let recent = query_audit(
            &current,
            &AuditFilter {
                limit: 5,
                ..AuditFilter::default()
            },
        )
        .unwrap();
        let recent_ids: Vec<&str> = recent
            .iter()
            .filter_map(|r| r.audit_id.as_deref())
            .collect();
        assert_eq!(
            recent_ids,
            ["cur-446", "cur-447", "cur-448", "cur-449", "u-exec"]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

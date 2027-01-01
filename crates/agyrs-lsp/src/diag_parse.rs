use crate::position::{
    PositionEncoding, byte_col_to_lsp_col, lsp_pos_to_one_based_utf8, nth_line_without_eol,
};
use crate::types::{
    LspDiagnostic, LspDiagnosticRelated, LspDiagnosticSeverity, LspError, LspLocation,
};
use agyrs_core::encoding::{
    BoundedTextReadWithMeta, RequestedEncoding, read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::paths::{
    canonicalize_best_effort, file_uri_to_path, strip_windows_verbatim, to_posix_path,
};
use serde_json::Value;
use std::collections::{HashMap, hash_map::Entry};
use std::path::{Path, PathBuf};

const MAX_RELATED_PER_DIAGNOSTIC: usize = 3;
const MAX_RELATED_FILE_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn parse_pos(val: Option<&Value>) -> Option<(u32, u32)> {
    let obj = val?;
    let line = u32::try_from(obj.get("line")?.as_u64()?).ok()?;
    let col = u32::try_from(obj.get("character")?.as_u64()?).ok()?;
    Some((line, col))
}

fn diag_path_key(path: &Path) -> String {
    let canon = strip_windows_verbatim(canonicalize_best_effort(path));
    let posix = to_posix_path(&canon.to_string_lossy());
    posix.to_ascii_lowercase()
}

fn read_cached_text<'a>(
    cache: &'a mut HashMap<PathBuf, Option<String>>,
    canon: &Path,
    max_file_bytes: u64,
) -> Option<&'a str> {
    cache
        .entry(canon.to_path_buf())
        .or_insert_with(|| {
            read_text_file_bounded_auto_gb_with_meta(
                canon,
                max_file_bytes,
                RequestedEncoding::Auto,
                false,
            )
            .ok()
            .and_then(|r| match r {
                BoundedTextReadWithMeta::Ok(d, _) => Some(d.raw_content),
                _ => None,
            })
        })
        .as_deref()
}

fn parse_related_information(
    item: &Value,
    primary_path_key: &str,
    primary_content: Option<&str>,
    encoding: PositionEncoding,
    file_cache: &mut HashMap<PathBuf, Option<String>>,
) -> Vec<LspDiagnosticRelated> {
    let Some(entries) = item.get("relatedInformation").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut related = Vec::with_capacity(entries.len().min(MAX_RELATED_PER_DIAGNOSTIC));
    for entry in entries {
        if related.len() >= MAX_RELATED_PER_DIAGNOSTIC {
            break;
        }
        let Some(message) = entry
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
        else {
            continue;
        };
        let Some(loc) = entry.get("location") else {
            continue;
        };
        let Some(loc_uri) = loc.get("uri").and_then(Value::as_str) else {
            continue;
        };
        let Some(loc_path) = file_uri_to_path(loc_uri) else {
            continue;
        };
        let Some((rsl, rsc)) = loc
            .get("range")
            .and_then(|range| parse_pos(range.get("start")))
        else {
            continue;
        };
        let rel_canon = canonicalize_best_effort(&loc_path);
        let rel_key = diag_path_key(&rel_canon);
        let rel_text = if rel_key == primary_path_key {
            primary_content
        } else {
            read_cached_text(file_cache, &rel_canon, MAX_RELATED_FILE_BYTES)
        };
        let (line, column) = lsp_pos_to_one_based_utf8(rel_text, rsl, rsc, encoding);
        let candidate = LspDiagnosticRelated {
            path: rel_canon,
            line,
            column,
            message: message.to_string(),
        };
        if !related.contains(&candidate) {
            related.push(candidate);
        }
    }
    related
}

fn sort_diagnostics(diags: &mut [LspDiagnostic]) {
    diags.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.line.cmp(&b.line))
            .then(a.column.cmp(&b.column))
            .then(a.end_line.cmp(&b.end_line))
            .then(a.end_column.cmp(&b.end_column))
            .then(a.code.cmp(&b.code))
            .then(a.message.cmp(&b.message))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.source.cmp(&b.source))
    });
}

pub(crate) fn parse_diagnostics_for_file(
    path: &Path,
    items: &[Value],
    raw_content: Option<&str>,
    encoding: PositionEncoding,
) -> Vec<LspDiagnostic> {
    let canon = canonicalize_best_effort(path);
    let primary_key = diag_path_key(&canon);
    let mut file_cache: HashMap<PathBuf, Option<String>> = HashMap::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(range) = item.get("range") else {
            continue;
        };
        let (sl, sc) = parse_pos(range.get("start")).unwrap_or((0, 0));
        let (el, ec) = parse_pos(range.get("end")).unwrap_or((sl, sc));
        let (line, column) = lsp_pos_to_one_based_utf8(raw_content, sl, sc, encoding);
        let (end_line, end_column) = lsp_pos_to_one_based_utf8(raw_content, el, ec, encoding);
        let severity =
            LspDiagnosticSeverity::from_lsp_code(item.get("severity").and_then(|v| v.as_u64()));
        let code = item.get("code").and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
        let source = item
            .get("source")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let message = item
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let related =
            parse_related_information(item, &primary_key, raw_content, encoding, &mut file_cache);
        out.push(LspDiagnostic {
            path: canon.clone(),
            line,
            column,
            end_line,
            end_column,
            severity,
            code,
            source,
            message,
            related,
        });
    }
    sort_diagnostics(&mut out);
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DiagDedupKey {
    path_key: String,
    line: u32,
    column: u32,
    end_line: u32,
    end_column: u32,
    severity: LspDiagnosticSeverity,
    code: Option<String>,
    normalized_message: String,
}

fn normalize_diag_message(msg: &str) -> String {
    msg.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalized_opt_text(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn diag_dedup_key(d: &LspDiagnostic) -> DiagDedupKey {
    DiagDedupKey {
        path_key: diag_path_key(&d.path),
        line: d.line,
        column: d.column,
        end_line: d.end_line,
        end_column: d.end_column,
        severity: d.severity,
        code: normalized_opt_text(d.code.as_deref()),
        normalized_message: normalize_diag_message(&d.message),
    }
}

fn diag_richness(d: &LspDiagnostic) -> (usize, bool, bool, usize) {
    (
        d.related.len(),
        d.source.as_deref().is_some_and(|s| !s.trim().is_empty()),
        d.code.as_deref().is_some_and(|s| !s.trim().is_empty()),
        d.message.len(),
    )
}

fn merge_duplicate_diagnostic(existing: &mut LspDiagnostic, candidate: LspDiagnostic) {
    let other = if diag_richness(&candidate) > diag_richness(existing) {
        std::mem::replace(existing, candidate)
    } else {
        candidate
    };
    if existing
        .source
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
        && other
            .source
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    {
        existing.source = other.source;
    }
    if existing.code.as_deref().is_none_or(|s| s.trim().is_empty())
        && other.code.as_deref().is_some_and(|s| !s.trim().is_empty())
    {
        existing.code = other.code;
    }
}

/// Merges pull and push diagnostics, deduplicating by canonical location/severity/code/message
/// while preferring entries with richer metadata (`related`, `source`, `code`).
pub(crate) fn merge_and_dedup_diagnostics(
    pull: Vec<LspDiagnostic>,
    push: Vec<LspDiagnostic>,
) -> Vec<LspDiagnostic> {
    let mut by_key: HashMap<DiagDedupKey, LspDiagnostic> =
        HashMap::with_capacity(pull.len() + push.len());
    for diag in pull.into_iter().chain(push) {
        let key = diag_dedup_key(&diag);
        match by_key.entry(key) {
            Entry::Occupied(mut occ) => merge_duplicate_diagnostic(occ.get_mut(), diag),
            Entry::Vacant(vac) => {
                vac.insert(diag);
            }
        }
    }
    let mut out: Vec<LspDiagnostic> = by_key.into_values().collect();
    sort_diagnostics(&mut out);
    out
}

pub(crate) fn parse_reference_locations(
    result: &Value,
    position_encoding: PositionEncoding,
    max_file_bytes: u64,
) -> Result<Vec<LspLocation>, LspError> {
    // Null and [] are valid empty replies. A malformed item invalidates
    // the count, so let the caller fall back instead of dropping locations.
    let malformed = || LspError::Protocol {
        method: "textDocument/references".into(),
        message: "malformed or unsupported reference location".into(),
    };
    let items = match result {
        Value::Null => return Ok(Vec::new()),
        Value::Array(items) => items,
        _ => return Err(malformed()),
    };
    let mut out = Vec::with_capacity(items.len());
    let mut file_cache: HashMap<PathBuf, Option<String>> = HashMap::new();
    for item in items {
        let loc_path = item
            .get("uri")
            .and_then(Value::as_str)
            .and_then(file_uri_to_path)
            .filter(|p| p.is_absolute())
            .ok_or_else(malformed)?;
        let canon = canonicalize_best_effort(&loc_path);
        let range = item.get("range").ok_or_else(malformed)?;
        let (sl, sc) = parse_pos(range.get("start")).ok_or_else(malformed)?;
        let (el, ec) = parse_pos(range.get("end")).ok_or_else(malformed)?;
        if (sl, sc) > (el, ec) {
            return Err(malformed());
        }
        let text_opt = read_cached_text(&mut file_cache, &canon, max_file_bytes);
        let (line, column) = lsp_pos_to_one_based_utf8(text_opt, sl, sc, position_encoding);
        let (end_line, end_column) = lsp_pos_to_one_based_utf8(text_opt, el, ec, position_encoding);
        out.push(LspLocation {
            path: canon,
            line,
            column,
            end_line,
            end_column,
        });
    }
    Ok(out)
}

pub(crate) fn to_lsp_col(
    raw_content: &str,
    line0: u32,
    utf8_byte_col0: u32,
    encoding: PositionEncoding,
) -> u32 {
    match nth_line_without_eol(raw_content, line0) {
        Some(line) => byte_col_to_lsp_col(line, utf8_byte_col0 as usize, encoding),
        None => utf8_byte_col0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::paths::path_to_file_uri;
    use proptest::prelude::*;
    use serde_json::json;
    use std::collections::HashSet;

    fn make_diag(
        path: &str,
        (line, column): (u32, u32),
        severity: LspDiagnosticSeverity,
        code: Option<&str>,
        source: Option<&str>,
        message: &str,
        related: Vec<LspDiagnosticRelated>,
    ) -> LspDiagnostic {
        LspDiagnostic {
            path: PathBuf::from(path),
            line,
            column,
            end_line: line,
            end_column: column + 4,
            severity,
            code: code.map(ToOwned::to_owned),
            source: source.map(ToOwned::to_owned),
            message: message.to_string(),
            related,
        }
    }

    #[test]
    fn malformed_reference_locations_cannot_be_reported_as_complete() {
        let parse = |value: Value| parse_reference_locations(&value, PositionEncoding::Utf16, 1024);
        assert!(parse(Value::Null).unwrap().is_empty());
        assert!(parse(json!([])).unwrap().is_empty());
        let uri = path_to_file_uri(&std::env::current_exe().unwrap()).unwrap();
        let location = json!({"uri":uri, "range":{
            "start":{"line":0, "character":2}, "end":{"line":0, "character":4}
        }});
        assert_eq!(parse(json!([location])).unwrap().len(), 1);
        for invalid in [
            json!({}),
            json!([location, null]),
            json!([{"uri":uri}]),
            json!([{"uri":uri, "range":{
                "start":{"line":1, "character":0}, "end":{"line":0, "character":0}
            }}]),
        ] {
            assert!(matches!(parse(invalid), Err(LspError::Protocol { .. })));
        }
    }

    #[test]
    fn parse_diagnostics_parses_related_information_utf16_multifile_and_caps_at_three() {
        let dir = std::env::temp_dir().join(format!("agyrs-diag-related-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");

        let main_rs = dir.join("main.rs");
        let helper_rs = dir.join("helper.rs");
        let main_src = "let 🦀 = 1;\nlet r = &data;\ndata.push(1);\n";
        let helper_src = "pub fn 中(x: &str) {}\n";
        std::fs::write(&main_rs, main_src).expect("write main.rs");
        std::fs::write(&helper_rs, helper_src).expect("write helper.rs");

        let main_uri = path_to_file_uri(&canonicalize_best_effort(&main_rs)).expect("main uri");
        let helper_uri =
            path_to_file_uri(&canonicalize_best_effort(&helper_rs)).expect("helper uri");
        let items = vec![json!({
            "range": {
                "start": { "line": 2, "character": 0 },
                "end": { "line": 2, "character": 4 }
            },
            "severity": 1,
            "code": "E0502",
            "source": "rustc",
            "message": "cannot borrow `data` as mutable\nmutable borrow occurs here",
            "relatedInformation": [
                {
                    "location": {
                        "uri": "not-a-file-uri://ignored",
                        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }
                    },
                    "message": "should skip invalid uri"
                },
                {
                    "location": {
                        "uri": main_uri,
                        "range": { "start": { "line": 1, "character": 8 }, "end": { "line": 1, "character": 13 } }
                    },
                    "message": "   "
                },
                {
                    "location": {
                        "uri": main_uri,
                        "range": { "start": { "line": 0, "character": 6 }, "end": { "line": 0, "character": 7 } }
                    },
                    "message": "immutable borrow occurs here"
                },
                {
                    "location": {
                        "uri": helper_uri,
                        "range": { "start": { "line": 0, "character": 8 }, "end": { "line": 0, "character": 9 } }
                    },
                    "message": "helper signature defined here"
                },
                {
                    "location": {
                        "uri": main_uri,
                        "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 3 } }
                    },
                    "message": "third note kept"
                },
                {
                    "location": {
                        "uri": main_uri,
                        "range": { "start": { "line": 2, "character": 0 }, "end": { "line": 2, "character": 4 } }
                    },
                    "message": "fourth note truncated"
                }
            ]
        })];

        let parsed =
            parse_diagnostics_for_file(&main_rs, &items, Some(main_src), PositionEncoding::Utf16);
        assert_eq!(parsed.len(), 1);
        let d = &parsed[0];
        assert_eq!(d.code.as_deref(), Some("E0502"));
        assert_eq!(d.related.len(), 3, "must cap relatedInformation at 3");

        // Line 0 of main.rs: "let 🦀 = 1;" -> "let " (4 UTF-16) + '🦀' (2 UTF-16, 4 UTF-8) = UTF-16 col 6 => UTF-8 byte 8 => 1-based col 9.
        assert_eq!(d.related[0].path, canonicalize_best_effort(&main_rs));
        assert_eq!(d.related[0].line, 1);
        assert_eq!(d.related[0].column, 9);
        assert_eq!(d.related[0].message, "immutable borrow occurs here");

        // Line 0 of helper.rs: "pub fn 中(x: &str) {}" -> "pub fn " (7) + '中' (1 UTF-16, 3 UTF-8) = UTF-16 col 8 => UTF-8 byte 10 => 1-based col 11.
        assert_eq!(d.related[1].path, canonicalize_best_effort(&helper_rs));
        assert_eq!(d.related[1].line, 1);
        assert_eq!(d.related[1].column, 11);
        assert_eq!(d.related[1].message, "helper signature defined here");

        assert_eq!(d.related[2].message, "third note kept");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_and_dedup_diagnostics_prefers_richer_entry_and_merges_disjoint() {
        let rel = LspDiagnosticRelated {
            path: PathBuf::from("src/lib.rs"),
            line: 10,
            column: 5,
            message: "first borrow here".into(),
        };
        let pull_sparse = make_diag(
            "C:/repo/src/lib.rs",
            (12, 5),
            LspDiagnosticSeverity::Error,
            Some("E0502"),
            None,
            "cannot borrow  data\nas mutable",
            vec![],
        );
        let push_rich = make_diag(
            "c:/repo/src/lib.rs",
            (12, 5),
            LspDiagnosticSeverity::Error,
            Some("E0502"),
            Some("rustc"),
            "cannot borrow data as mutable",
            vec![rel.clone()],
        );
        let push_clippy = make_diag(
            "c:/repo/src/lib.rs",
            (20, 1),
            LspDiagnosticSeverity::Warning,
            Some("clippy::needless_return"),
            Some("clippy"),
            "unneeded `return` statement",
            vec![],
        );

        let merged = merge_and_dedup_diagnostics(vec![pull_sparse], vec![push_rich, push_clippy]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].severity, LspDiagnosticSeverity::Error);
        assert_eq!(merged[0].source.as_deref(), Some("rustc"));
        assert_eq!(merged[0].related, vec![rel]);
        assert_eq!(merged[1].severity, LspDiagnosticSeverity::Warning);
        assert_eq!(merged[1].code.as_deref(), Some("clippy::needless_return"));
    }

    fn lite_cfg() -> ProptestConfig {
        ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    fn arb_severity() -> impl Strategy<Value = LspDiagnosticSeverity> {
        prop_oneof![
            Just(LspDiagnosticSeverity::Error),
            Just(LspDiagnosticSeverity::Warning),
            Just(LspDiagnosticSeverity::Information),
            Just(LspDiagnosticSeverity::Hint),
        ]
    }

    fn arb_diag() -> impl Strategy<Value = LspDiagnostic> {
        (
            prop_oneof![Just("src/a.rs"), Just("src/b.rs")],
            1u32..5,
            1u32..8,
            arb_severity(),
            prop_oneof![Just(None), Just(Some("E0502")), Just(Some("W001"))],
            prop_oneof![Just(None), Just(Some("rustc")), Just(Some("rust-analyzer"))],
            prop_oneof![
                Just("borrow error"),
                Just("borrow  error"),
                Just("borrow\nerror"),
                Just("unused variable"),
            ],
            0usize..=3,
        )
            .prop_map(
                |(path, line, col, severity, code, source, msg, rel_count)| {
                    let related = (0..rel_count)
                        .map(|idx| LspDiagnosticRelated {
                            path: PathBuf::from(path),
                            line: line + idx as u32,
                            column: 1,
                            message: format!("note {idx}"),
                        })
                        .collect();
                    make_diag(path, (line, col), severity, code, source, msg, related)
                },
            )
    }

    proptest! {
        #![proptest_config(lite_cfg())]

        #[test]
        fn prop_merge_and_dedup_is_idempotent_unique_complete_and_sorted(
            pull in proptest::collection::vec(arb_diag(), 0..12),
            push in proptest::collection::vec(arb_diag(), 0..12),
        ) {
            let mut max_rel_by_key: HashMap<DiagDedupKey, usize> = HashMap::new();
            let mut any_src_by_key: HashMap<DiagDedupKey, bool> = HashMap::new();
            for d in pull.iter().chain(push.iter()) {
                let k = diag_dedup_key(d);
                let cur = max_rel_by_key.entry(k.clone()).or_insert(0);
                *cur = (*cur).max(d.related.len());
                let has_src = d.source.as_deref().is_some_and(|s| !s.trim().is_empty());
                let src_flag = any_src_by_key.entry(k).or_insert(false);
                *src_flag |= has_src;
            }

            let merged = merge_and_dedup_diagnostics(pull, push);

            // Uniqueness and completeness.
            let mut seen = HashSet::new();
            for d in &merged {
                let k = diag_dedup_key(d);
                prop_assert!(seen.insert(k.clone()), "duplicate key in merged output");
                prop_assert_eq!(d.related.len(), max_rel_by_key[&k]);
                if any_src_by_key[&k] {
                    prop_assert!(d.source.as_deref().is_some_and(|s| !s.trim().is_empty()));
                }
            }
            prop_assert_eq!(seen.len(), max_rel_by_key.len());

            // Canonical sort order.
            for win in merged.windows(2) {
                let a = &win[0];
                let b = &win[1];
                let ord = a.severity.cmp(&b.severity)
                    .then(a.line.cmp(&b.line))
                    .then(a.column.cmp(&b.column))
                    .then(a.end_line.cmp(&b.end_line))
                    .then(a.end_column.cmp(&b.end_column))
                    .then(a.code.cmp(&b.code))
                    .then(a.message.cmp(&b.message));
                prop_assert!(ord.is_le());
            }

            // Idempotence.
            let idem_self = merge_and_dedup_diagnostics(merged.clone(), merged.clone());
            prop_assert_eq!(&idem_self, &merged);
            let idem_empty = merge_and_dedup_diagnostics(merged.clone(), Vec::new());
            prop_assert_eq!(&idem_empty, &merged);
        }

        #[test]
        fn prop_windows_path_keys_agree_across_open_doc_diag_and_uri(
            drive in prop_oneof![Just('C'), Just('c'), Just('D'), Just('d')],
            dirs in proptest::collection::vec("[A-Za-z0-9 _+-]{1,10}", 1..4),
            stem in "[A-Za-z0-9 _+-]{1,10}",
            ext in prop_oneof![Just("rs"), Just("ts"), Just("TSX"), Just("Py")],
            use_backslash in any::<bool>(),
            verbatim in any::<bool>(),
        ) {

            let sep = if use_backslash { "\\" } else { "/" };
            let clean_dirs: Vec<String> = dirs
                .into_iter()
                .map(|d| d.trim().to_string())
                .filter(|d| !d.is_empty() && d != "." && d != "..")
                .collect();
            let clean_stem = stem.trim();
            prop_assume!(!clean_dirs.is_empty() && !clean_stem.is_empty());

            let tail = format!("{}{sep}{clean_stem}.{ext}", clean_dirs.join(sep));
            let base_str = if verbatim {
                format!(r"\\?\{drive}:\{}", tail.replace('/', "\\"))
            } else {
                format!("{drive}:{sep}{tail}")
            };
            let flipped_drive = if drive.is_ascii_uppercase() {
                drive.to_ascii_lowercase()
            } else {
                drive.to_ascii_uppercase()
            };
            let alt_str = format!(
                "{flipped_drive}:/{}",
                tail.replace('\\', "/").to_ascii_uppercase()
            );

            let p1 = PathBuf::from(&base_str);
            let p2 = PathBuf::from(&alt_str);
            let canon1 = agyrs_core::paths::canonicalize_best_effort(&p1);
            let k_diag_1 = diag_path_key(&p1);
            let k_diag_2 = diag_path_key(&p2);
            let k_open_raw = crate::client::open_doc_key(&p1);
            let k_open_1 = crate::client::open_doc_key(&canon1);
            let uri_1 = agyrs_core::paths::path_to_file_uri(&p1);
            let uri_2 = agyrs_core::paths::path_to_file_uri(&p2);
            prop_assume!(uri_1.is_some() && uri_2.is_some());
            let k_uri_1 = crate::transport::normalize_uri_key(uri_1.as_deref().unwrap_or_default());
            let k_uri_2 = crate::transport::normalize_uri_key(uri_2.as_deref().unwrap_or_default());

            prop_assert_eq!(&k_diag_1, &k_diag_2);
            prop_assert_eq!(&k_open_raw, &k_diag_1);
            prop_assert_eq!(&k_open_1, &k_diag_1);
            prop_assert_eq!(&k_uri_1, &k_diag_1);
            prop_assert_eq!(&k_uri_2, &k_diag_1);
        }

        #[test]
        fn prop_windows_long_path_boundary_keys_agree_across_open_doc_diag_and_uri(
            drive in prop_oneof![Just('C'), Just('c'), Just('D'), Just('d')],
            seg in "[A-Za-z][A-Za-z0-9_-]{14,18}",
            leaf in "[A-Za-z][A-Za-z0-9_-]{14,24}",
        ) {

            // Build a path where parent is < 240 UTF-16 units while full path crosses >= 240.
            let mut parent = format!("{drive}:");
            while parent.len() + seg.len() + 1 < 236 {
                parent.push('\\');
                parent.push_str(&seg);
            }
            let full = format!("{parent}\\{leaf}.rs");
            prop_assume!(parent.len() < 240 && full.len() >= 240);

            let plain = PathBuf::from(&full);
            let verbatim = PathBuf::from(format!(r"\\?\{full}"));
            let k_diag_plain = diag_path_key(&plain);
            let k_diag_verbatim = diag_path_key(&verbatim);
            let k_open_plain = crate::client::open_doc_key(&plain);
            let k_open_verbatim = crate::client::open_doc_key(&verbatim);
            let uri_plain = agyrs_core::paths::path_to_file_uri(&plain);
            let uri_verbatim = agyrs_core::paths::path_to_file_uri(&verbatim);
            prop_assume!(uri_plain.is_some() && uri_verbatim.is_some());
            let k_uri_plain =
                crate::transport::normalize_uri_key(uri_plain.as_deref().unwrap_or_default());
            let k_uri_verbatim =
                crate::transport::normalize_uri_key(uri_verbatim.as_deref().unwrap_or_default());

            prop_assert_eq!(&k_diag_plain, &k_diag_verbatim);
            prop_assert_eq!(&k_open_plain, &k_diag_plain);
            prop_assert_eq!(&k_open_verbatim, &k_diag_plain);
            prop_assert_eq!(&k_uri_plain, &k_diag_plain);
            prop_assert_eq!(&k_uri_verbatim, &k_diag_plain);
        }
    }
}

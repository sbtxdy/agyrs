//! Hardening tests for GB18030 full-pipeline fidelity, single-step atomic swap zero-ENOENT
//! concurrent reader safety, orphan backup hints, and ambiguous multi-match snippets.

use super::{TestDir, default_cfg, run_with_syntax};
use crate::run_apply_edits;
use agyrs_core::encoding::{
    DetectedEncoding, RequestedEncoding, decode_text_buffer_with_gb_fallback, encode_text_buffer,
};
use serde_json::json;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn assert_no_temp_residue(dir: &Path) {
    for entry in fs::read_dir(dir).expect("read dir").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".agy-tmp") && !name.contains(".agy-bak") && !name.contains(".agy-rb"),
            "unexpected temp/backup residue: {name}"
        );
    }
}

#[tokio::test]
async fn gb18030_hunk_edit_preserves_encoding_and_crlf_and_rejects_unmappable_atomically() {
    let dir = TestDir::new("gb18030-hunks");
    let file = dir.path().join("legacy.txt");
    let orig_text = "标题 = 旧版本\r\n作者 = 张三\r\n";
    let orig_bytes = encode_text_buffer(orig_text, DetectedEncoding::Gb18030, false);
    assert!(
        std::str::from_utf8(&orig_bytes).is_err(),
        "fixture must be non-UTF-8 GB18030"
    );
    fs::write(&file, &orig_bytes).expect("write gb18030 fixture");

    // 1. Valid hunk edit preserves GB18030 encoding and CRLF line endings.
    let ok = run_apply_edits(
        json!({
            "show_diff": true,
            "edits": [{
                "path": "legacy.txt",
                "hunks": [{ "target": "旧版本", "replacement": "新版本" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !ok.is_error,
        "expected GB18030 edit to succeed: {}",
        ok.text
    );
    assert!(ok.text.contains("-标题 = 旧版本"), "{}", ok.text);
    assert!(ok.text.contains("+标题 = 新版本"), "{}", ok.text);

    let updated_raw = fs::read(&file).expect("read updated gb18030");
    assert!(
        std::str::from_utf8(&updated_raw).is_err(),
        "updated file must remain GB18030 rather than silently converting to UTF-8"
    );
    let expected_raw = encode_text_buffer(
        "标题 = 新版本\r\n作者 = 张三\r\n",
        DetectedEncoding::Gb18030,
        false,
    );
    assert_eq!(updated_raw, expected_raw);
    assert_no_temp_residue(dir.path());

    // 2. Inserting a scalar unmappable in WHATWG GB18030 (U+E5E5) fails closed atomically.
    let bad = run_apply_edits(
        json!({
            "edits": [{
                "path": "legacy.txt",
                "hunks": [{ "target": "张三", "replacement": "张三\u{E5E5}" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        bad.is_error,
        "unmappable GB18030 scalar must fail closed: {}",
        bad.text
    );
    assert!(
        bad.text.contains("without data loss"),
        "expected data-loss encoding diagnostic: {}",
        bad.text
    );
    assert_eq!(
        fs::read(&file).expect("read untouched gb18030"),
        expected_raw,
        "failed strict encode must leave disk bytes untouched"
    );
    assert_no_temp_residue(dir.path());
}

#[tokio::test]
async fn create_honors_explicit_utf8_bom_and_overwrite_preserves_disk_bom() {
    let dir = TestDir::new("create-bom");
    let body = "Write-Output '中文'\r\n";
    for (file, bom) in [("bom.ps1", "\u{feff}"), ("plain.ps1", "")] {
        let path = dir.path().join(file);
        for (overwrite, prefix, suffix) in [
            (false, bom, ""),
            (
                true,
                if bom.is_empty() { "\u{feff}" } else { "" },
                "# changed\r\n",
            ),
        ] {
            let request = json!({"edits": [{
                "path": file, "create": format!("{prefix}{body}{suffix}"), "overwrite": overwrite
            }]});
            let out = run_apply_edits(request, dir.path(), default_cfg()).await;
            assert!(!out.is_error, "{}", out.text);
            assert_eq!(
                fs::read(&path).unwrap(),
                format!("{bom}{body}{suffix}").as_bytes()
            );
        }
    }
}

#[tokio::test]
async fn gb18030_create_overwrite_preserves_encoding_while_corrupt_bytes_allow_utf8_recovery() {
    let dir = TestDir::new("gb18030-overwrite");
    let gb_file = dir.path().join("cfg.ini");
    let orig_gb = encode_text_buffer("名称=旧值\n", DetectedEncoding::Gb18030, false);
    fs::write(&gb_file, &orig_gb).expect("write gb18030 ini");

    // 1. Overwriting an existing GB18030 file preserves GB18030 bytes.
    let ok = run_apply_edits(
        json!({
            "edits": [{
                "path": "cfg.ini",
                "create": "名称=新值\n",
                "overwrite": true
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !ok.is_error,
        "GB18030 create+overwrite should succeed: {}",
        ok.text
    );
    let after = fs::read(&gb_file).expect("read overwritten gb18030");
    assert_eq!(
        after,
        encode_text_buffer("名称=新值\n", DetectedEncoding::Gb18030, false)
    );

    // 2. Overwriting a GB18030 file with unmappable U+E5E5 fails closed without touching disk.
    let rejected = run_apply_edits(
        json!({
            "edits": [{
                "path": "cfg.ini",
                "create": "名称=\u{E5E5}\n",
                "overwrite": true
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        rejected.is_error,
        "expected strict rejection: {}",
        rejected.text
    );
    assert_eq!(fs::read(&gb_file).expect("unchanged"), after);

    // 3. A genuinely invalid non-UTF-8/non-GB18030 file still refuses hunk edits but allows
    //    explicit full recovery via create + overwrite: true into UTF-8.
    let corrupt_file = dir.path().join("corrupt.txt");
    fs::write(&corrupt_file, [b'a', 0xFF, 0x80, b'b']).expect("write corrupt");
    let hunk_err = run_apply_edits(
        json!({
            "edits": [{
                "path": "corrupt.txt",
                "hunks": [{ "target": "a", "replacement": "z" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(hunk_err.is_error);
    assert!(
        hunk_err.text.contains("not valid UTF-8 or GB18030"),
        "{}",
        hunk_err.text
    );

    let recover = run_apply_edits(
        json!({
            "edits": [{
                "path": "corrupt.txt",
                "create": "recovered utf-8\n",
                "overwrite": true
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !recover.is_error,
        "recovery overwrite failed: {}",
        recover.text
    );
    assert_eq!(
        fs::read_to_string(&corrupt_file).expect("read recovered"),
        "recovered utf-8\n"
    );
    assert_no_temp_residue(dir.path());
}

#[tokio::test]
async fn gb18030_delete_and_strict_syntax_check_work_end_to_end() {
    let dir = TestDir::new("gb18030-syntax-delete");
    let rs_file = dir.path().join("mod_gb.rs");
    let gb_rs = encode_text_buffer(
        "// 中文注释\nfn answer() -> i32 {\n    42\n}\n",
        DetectedEncoding::Gb18030,
        false,
    );
    fs::write(&rs_file, &gb_rs).expect("write gb18030 rust file");

    // Strict syntax check catches net-new error inside a GB18030 Rust file.
    let broken = run_with_syntax(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "mod_gb.rs",
                "hunks": [{ "target": "    42", "replacement": "    SYNTAX_ERR" }]
            }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(
        broken.is_error,
        "strict syntax_check must block GB18030 syntax error: {}",
        broken.text
    );
    assert_eq!(fs::read(&rs_file).expect("unchanged"), gb_rs);

    // Valid edit passes strict syntax_check and stays GB18030.
    let valid = run_with_syntax(
        json!({
            "syntax_check": "strict",
            "edits": [{
                "path": "mod_gb.rs",
                "hunks": [{ "target": "    42", "replacement": "    99" }]
            }]
        }),
        &dir,
        default_cfg(),
    )
    .await;
    assert!(
        !valid.is_error,
        "valid GB18030 edit should pass strict syntax_check: {}",
        valid.text
    );
    let decoded = decode_text_buffer_with_gb_fallback(
        &fs::read(&rs_file).expect("read gb rs"),
        "mod_gb.rs",
        RequestedEncoding::Auto,
        true,
    )
    .expect("decode updated gb18030");
    assert_eq!(decoded.encoding, DetectedEncoding::Gb18030);
    assert!(decoded.raw_content.contains("99"));

    // Delete on GB18030 file reports readable diff lines and accurate line_delta.
    let deleted = run_apply_edits(
        json!({
            "show_diff": true,
            "edits": [{ "path": "mod_gb.rs", "delete": true }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!deleted.is_error, "GB18030 delete failed: {}", deleted.text);
    assert!(deleted.text.contains("-// 中文注释"), "{}", deleted.text);
    assert!(!rs_file.exists());
    assert_no_temp_residue(dir.path());
}

#[tokio::test]
async fn concurrent_reader_observes_zero_enoent_and_no_torn_reads_across_atomic_commits() {
    let dir = TestDir::new("zero-enoent-concurrent");
    let target = dir.path().join("live.txt");
    fs::write(&target, "version = 0000\n").expect("seed target");

    let stop = Arc::new(AtomicBool::new(false));
    let reads_ok = Arc::new(AtomicUsize::new(0));
    let enoent_hits = Arc::new(AtomicUsize::new(0));
    let torn_hits = Arc::new(AtomicUsize::new(0));

    let reader_path = target.clone();
    let reader_stop = Arc::clone(&stop);
    let reader_ok = Arc::clone(&reads_ok);
    let reader_enoent = Arc::clone(&enoent_hits);
    let reader_torn = Arc::clone(&torn_hits);

    let reader = std::thread::spawn(move || {
        while !reader_stop.load(Ordering::Relaxed) {
            match fs::read_to_string(&reader_path) {
                Ok(content) => {
                    reader_ok.fetch_add(1, Ordering::Relaxed);
                    let valid = content.len() == "version = 0000\n".len()
                        && content.starts_with("version = ")
                        && content.ends_with('\n')
                        && content[10..14].bytes().all(|b| b.is_ascii_digit());
                    if !valid {
                        reader_torn.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    reader_enoent.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    // Transient Windows sharing errors are tolerated by reader retry; only ENOENT
                    // or torn bytes would violate single-step atomic visibility.
                }
            }
        }
    });

    const ITERATIONS: usize = 60;
    for i in 0..ITERATIONS {
        let prev = format!("version = {i:04}");
        let next = format!("version = {:04}", i + 1);
        let out = run_apply_edits(
            json!({
                "edits": [{
                    "path": "live.txt",
                    "hunks": [{ "target": prev, "replacement": next }]
                }]
            }),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            !out.is_error,
            "commit iteration {i} unexpectedly failed: {}",
            out.text
        );
    }

    stop.store(true, Ordering::Relaxed);
    reader.join().expect("reader thread panicked");

    let ok_count = reads_ok.load(Ordering::Relaxed);
    let enoent = enoent_hits.load(Ordering::Relaxed);
    let torn = torn_hits.load(Ordering::Relaxed);
    assert!(
        ok_count >= 50,
        "expected concurrent reader to observe many reads (got {ok_count})"
    );
    assert_eq!(
        enoent, 0,
        "single-step atomic rename must never expose ENOENT gap to concurrent readers (observed {enoent} ENOENTs across {ok_count} reads)"
    );
    assert_eq!(torn, 0, "reader must never observe partial/torn writes");
    assert_eq!(
        fs::read_to_string(&target).expect("final read"),
        format!("version = {ITERATIONS:04}\n")
    );
    assert_no_temp_residue(dir.path());
}

#[tokio::test]
async fn orphan_backup_hint_surfaces_on_missing_target_and_ambiguous_errors_show_snippets() {
    let dir = TestDir::new("orphan-and-ambiguous");

    // 1. Missing file with a stranded sibling `.missing.rs.agy-bak-*` surfaces recovery hint.
    let orphan = dir.path().join(".missing.rs.agy-bak-99999-1");
    fs::write(&orphan, "fn recovered() {}\n").expect("write orphan backup");
    let missing_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "missing.rs",
                "hunks": [{ "target": "old", "replacement": "new" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(missing_out.is_error);
    assert!(
        missing_out.text.contains(".missing.rs.agy-bak-99999-1"),
        "expected orphaned backup recovery hint: {}",
        missing_out.text
    );
    let _ = fs::remove_file(&orphan);

    // 2. Ambiguous multi-match diagnostics include per-line code snippets across all modes.
    let multi = dir.path().join("multi.rs");
    fs::write(
        &multi,
        "fn first() {\n\tlet value = 1; // alpha\n}\nfn second() {\n\tlet value = 1; // beta\n}\n",
    )
    .expect("write multi");

    let lit_err = run_apply_edits(
        json!({
            "edits": [{
                "path": "multi.rs",
                "hunks": [{ "target": "let value = 1;", "replacement": "let value = 2;" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(lit_err.is_error);
    assert!(
        lit_err.text.contains("L2: →let value = 1; // alpha"),
        "{}",
        lit_err.text
    );
    assert!(
        lit_err.text.contains("L5: →let value = 1; // beta"),
        "{}",
        lit_err.text
    );

    let indent_err = run_apply_edits(
        json!({
            "edits": [{
                "path": "multi.rs",
                "hunks": [{
                    "target": "let value = 1; // alpha",
                    "replacement": "let value = 2;"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!indent_err.is_error, "unique line should succeed");

    // Re-seed identical lines for ignore_indentation, regex, and anchored multi-match checks.
    fs::write(
        &multi,
        "section_a:\n  item = 1\nend_mark\nsection_b:\n    item = 1\nend_mark\n",
    )
    .expect("reseed multi");

    let ign_err = run_apply_edits(
        json!({
            "edits": [{
                "path": "multi.rs",
                "hunks": [{
                    "target": "item = 1",
                    "replacement": "item = 2",
                    "ignore_indentation": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(ign_err.is_error);
    assert!(ign_err.text.contains("L2:   item = 1"), "{}", ign_err.text);
    assert!(
        ign_err.text.contains("L5:     item = 1"),
        "{}",
        ign_err.text
    );

    let re_err = run_apply_edits(
        json!({
            "edits": [{
                "path": "multi.rs",
                "hunks": [{
                    "target": "item = \\d+",
                    "replacement": "item = 2",
                    "regex": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(re_err.is_error);
    assert!(re_err.text.contains("L2:   item = 1"), "{}", re_err.text);
    assert!(re_err.text.contains("L5:     item = 1"), "{}", re_err.text);

    let anc_err = run_apply_edits(
        json!({
            "edits": [{
                "path": "multi.rs",
                "hunks": [{
                    "target": "section_a:",
                    "end_target": "end_mark",
                    "replacement": "replaced"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(anc_err.is_error);
    assert!(anc_err.text.contains("L3: end_mark"), "{}", anc_err.text);
    assert!(anc_err.text.contains("L6: end_mark"), "{}", anc_err.text);
    assert_no_temp_residue(dir.path());
}

#[tokio::test]
async fn long_filename_edit_and_delete_avoid_enametoolong() {
    let dir = TestDir::new("long-filename-temp");
    // Construct a 190-byte basename where `.{name}.agy-tmp-{pid}-{seq}` would risk exceeding
    // strict path/component limits, exercising compact sibling staging and bounded backup prefixes.
    let long_name = format!("{}_component.txt", "a".repeat(175));
    let target = dir.path().join(&long_name);
    fs::write(&target, "alpha = 1\n").expect("write long filename");

    let edit_out = run_apply_edits(
        json!({
            "edits": [{
                "path": long_name,
                "hunks": [{ "target": "alpha = 1", "replacement": "alpha = 2" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !edit_out.is_error,
        "long filename edit failed: {}",
        edit_out.text
    );
    assert_eq!(
        fs::read_to_string(&target).expect("read edited"),
        "alpha = 2\n"
    );
    assert_no_temp_residue(dir.path());

    let del_out = run_apply_edits(
        json!({
            "edits": [{
                "path": long_name,
                "delete": true
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !del_out.is_error,
        "long filename delete failed: {}",
        del_out.text
    );
    assert!(!target.exists(), "long filename should be deleted");
    assert_no_temp_residue(dir.path());
}

#[tokio::test]
async fn isolated_cr_next_to_a_spliced_lf_survives_normalization_and_revision() {
    use crate::plan::hunk_plan::plan_hunks_for_content;
    use crate::plan::planner::HunkSource;
    use crate::types::EditHunk;
    use agyrs_core::encoding::normalize_crlf_cow;
    use agyrs_core::rev::content_rev;

    let dir = TestDir::new("isolated-cr");
    let file = dir.path().join("edge.txt");
    for (raw, replacement, expected_raw) in [
        ("a\rX\nb", "", "a\r\r\nb"),
        ("a\rX\nb", "\nY", "a\r\r\nY\nb"),
        ("a\rX\r\nb", "", "a\r\r\nb"),
        ("a\rX\r\nb", "\nY", "a\r\r\nY\r\nb"),
        ("u\r\na\rX\nb\r\nz\n", "", "u\r\na\r\r\nb\r\nz\n"),
        ("X\nb", "\r", "\r\r\nb"),
        ("a\rX", "\n", "a\r\r\n"),
        ("aX\nb", "\r\n", "a\n\nb"),
        ("aX\nb", "\r\r\n", "a\r\r\n\nb"),
    ] {
        fs::write(&file, raw).expect("write fixture");
        let original = normalize_crlf_cow(raw);
        let planned = plan_hunks_for_content(
            &HunkSource::new(&file, &original, None),
            &[EditHunk {
                target: "X".into(),
                replacement: replacement.into(),
                ..Default::default()
            }],
            "edge.txt",
            None,
            false,
            Vec::new(),
            Vec::new(),
        );
        assert!(planned.errors.is_empty(), "{:?}", planned.errors);
        let result = run_apply_edits(
            json!({"edits": [{"path": "edge.txt", "target": "X", "replacement": replacement}]}),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(!result.is_error, "{}", result.text);
        let disk = fs::read_to_string(&file).expect("read after edit");
        let reread = normalize_crlf_cow(&disk);
        assert_eq!(disk, expected_raw, "{raw:?}, X -> {replacement:?}");
        assert_eq!(reread, planned.new_normalized);
        assert_eq!(
            result.structured_content.unwrap()["revisions"]["edge.txt"],
            content_rev(&reread)
        );
    }
}

#[tokio::test]
async fn mixed_eol_context_hunk_preserves_untouched_line_endings_and_bomless_utf16_roundtrips() {
    let dir = TestDir::new("wave2-mixed-eol-utf16");

    // 1. Mixed LF/CRLF file edited with a multi-line context hunk must keep untouched EOLs exact.
    let mixed = dir.path().join("mixed.txt");
    fs::write(&mixed, b"alpha\r\nbeta\ngamma_old\r\ndelta\nepsilon\r\n").expect("write mixed");
    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "mixed.txt",
                "hunks": [{
                    "target": "alpha\nbeta\ngamma_old\ndelta\nepsilon",
                    "replacement": "alpha\nbeta\ngamma_new\ndelta\nepsilon"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out.is_error, "mixed EOL edit failed: {}", out.text);
    assert_eq!(
        fs::read(&mixed).expect("read mixed"),
        b"alpha\r\nbeta\ngamma_new\r\ndelta\nepsilon\r\n"
    );

    // 2. BOM-less UTF-16LE file edit preserves BOM-less UTF-16LE encoding and line endings.
    let utf16 = dir.path().join("nobom_utf16.txt");
    let orig_utf16 = encode_text_buffer(
        "first line\r\nsecond 中文\r\nthird line\r\n",
        DetectedEncoding::Utf16Le,
        false,
    );
    fs::write(&utf16, &orig_utf16).expect("write bomless utf16le");
    let out_u16 = run_apply_edits(
        json!({
            "edits": [{
                "path": "nobom_utf16.txt",
                "hunks": [{
                    "target": "second 中文",
                    "replacement": "second 更新"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !out_u16.is_error,
        "bomless utf16le edit failed: {}",
        out_u16.text
    );
    let updated_raw = fs::read(&utf16).expect("read updated utf16le");
    assert_eq!(
        updated_raw,
        encode_text_buffer(
            "first line\r\nsecond 更新\r\nthird line\r\n",
            DetectedEncoding::Utf16Le,
            false
        )
    );
    assert_no_temp_residue(dir.path());
}

#[tokio::test]
async fn windows_case_and_trailing_dot_aliases_dedup_and_block_duplicate_creates() {
    let dir = TestDir::new("wave2-win-aliases");
    let file = dir.path().join("sample.txt");
    fs::write(&file, "one\ntwo\n").expect("write sample");

    // Same existing file referenced via different case and trailing dot merges cleanly.
    let merged = run_apply_edits(
        json!({
            "edits": [
                { "path": "sample.txt", "hunks": [{ "target": "one", "replacement": "ONE" }] },
                { "path": "SAMPLE.TXT.", "hunks": [{ "target": "two", "replacement": "TWO" }] }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!merged.is_error, "alias merge failed: {}", merged.text);
    assert_eq!(fs::read_to_string(&file).expect("read"), "ONE\nTWO\n");

    // Duplicate creates for trailing-dot alias must collide and fail cleanly.
    let dup_create = run_apply_edits(
        json!({
            "edits": [
                { "path": "fresh.txt", "create": "a\n" },
                { "path": "FRESH.TXT.", "create": "b\n" }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        dup_create.is_error
            && dup_create.text.contains("duplicate create")
            && dup_create.text.contains("edits[0] fresh.txt")
            && dup_create.text.contains("edits[1] FRESH.TXT.")
            && dup_create.text.contains("[effects: none]")
            && !dup_create.text.contains("cannot mix"),
        "duplicate alias create should fail: {}",
        dup_create.text
    );
    assert!(!dir.path().join("fresh.txt").exists());

    let mixed = run_apply_edits(
        json!({"edits": [
            {"path":"sample.txt", "target":"ONE", "replacement":"changed"},
            {"path":"SAMPLE.TXT.", "create":"other", "overwrite":true}
        ]}),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        mixed.is_error
            && mixed.text.contains("cannot mix 'create' with other edits")
            && mixed.text.contains("edits[0] sample.txt")
            && mixed.text.contains("edits[1] SAMPLE.TXT.")
            && mixed.text.contains("[effects: none]")
            && !mixed.text.contains("duplicate create")
            && !mixed.text.contains("conflicts with another edit"),
        "{}",
        mixed.text
    );
    assert_eq!(fs::read(&file).unwrap(), b"ONE\nTWO\n");
    assert_no_temp_residue(dir.path());
}

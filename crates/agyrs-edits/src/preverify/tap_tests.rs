use super::*;

const OK: &str = concat!(
    "TAP version 13\n# Subtest: case\nok 1 - case\n",
    "  ---\n  duration_ms: 1.5\n  type: 'test'\n  ...\n",
    "1..1\n# tests 1\n# suites 0\n# pass 1\n# fail 0\n",
    "# cancelled 0\n# skipped 0\n# todo 0\n# duration_ms 3\n",
);
const NESTED: &str = concat!(
    "TAP version 13\n# Subtest: parent\n    # Subtest: child\n    ok 1 - child # SKIP\n",
    "      ---\n      duration_ms: 1\n      type: 'test'\n      ...\n    1..1\n",
    "ok 1 - parent\n  ---\n  duration_ms: 1\n  type: 'test'\n  ...\n",
    "# Subtest: group\nok 2 - group # SKIP\n  ---\n  duration_ms: 1\n  type: 'suite'\n  ...\n",
    "1..2\n# tests 2\n# suites 1\n# pass 1\n# fail 0\n",
    "# cancelled 0\n# skipped 1\n# todo 0\n# duration_ms 4\n",
);

fn check(text: &str, exit_code: i32) -> Checked<Report> {
    parse(
        text.as_bytes(),
        exit_code,
        "checks/spec.mjs",
        Path::new(r"D:\copy"),
        &mut 0,
    )
}

fn failure() -> String {
    OK.replace("ok 1", "not ok 1")
        .replace("# pass 1\n# fail 0", "# pass 0\n# fail 1")
        .replace(
            "  ...\n",
            concat!(
                "  error: |-\n    first\n    ...\n    # tests 999\n    not ok 2 - fake\n",
                "  code: 'ERR_ASSERTION'\n  stack: |-\n    private stack\n  ...\n"
            ),
        )
}

#[test]
fn repaired_failure_keeps_identity_and_only_reports_primary_details() {
    let baseline = check(&failure(), 1).expect("failure is valid baseline evidence");
    let candidate = check(OK, 0).expect("complete TAP");
    assert_eq!((baseline.tests, baseline.failed), (1, 1));
    assert_eq!(
        baseline.summary,
        "not ok 1 - case\ncode: 'ERR_ASSERTION'\nfirst"
    );
    assert_eq!((candidate.tests, candidate.failed), (1, 0));
    assert_eq!(candidate.summary, "ok 1 - case");
    assert_eq!(candidate.tests_sha256, baseline.tests_sha256);
    assert_eq!(candidate.tests_sha256, sha256_hex(b"0:false:4:case\n"));
    assert_eq!(
        output_sha256(b"stdout", b"stderr"),
        "a1107bb761403f83a5ca2cd5f15646a377b8951dd8b2974374127b2a90af1d16"
    );
}

#[test]
fn test_identity_preserves_unicode_trailing_spaces_and_escaped_hashes() {
    let name = r"测 \# skip comment ";
    let full =
        format!("early log\n---\n{}late log", OK.replace("case", name)).replace('\n', "\r\n");
    let actual = check(&full, 0).expect("one CRLF frame with diagnostics");
    assert_eq!(
        actual.tests_sha256,
        sha256_hex(format!("0:false:{}:{name}\n", name.len()).as_bytes())
    );
    assert_ne!(
        actual.tests_sha256,
        check(&full.replace(name, name.trim_end()), 0)
            .expect("trimmed")
            .tests_sha256
    );
    assert_eq!(actual.summary, format!("ok 1 - {name}"));
}

#[test]
fn plans_bind_nested_cases_skips_todos_and_suites_without_counting_suites_as_tests() {
    let original = check(NESTED, 0).expect("nested");
    assert_eq!((original.tests, original.skipped), (1, 1));
    assert_eq!(
        original.tests_sha256,
        sha256_hex(b"4:false:12:child # SKIP\n0:false:6:parent\n0:true:12:group # SKIP\n")
    );
    for changed in [
        NESTED.replace("child", "other"),
        NESTED.replace("group # SKIP", "group # TODO"),
        NESTED
            .replace("child # SKIP", "child # TODO")
            .replace("skipped 1", "skipped 0")
            .replace("todo 0", "todo 1"),
        NESTED.replace("child", r"check \# TODO"),
    ] {
        assert_ne!(
            check(&changed, 0).expect("changed set").tests_sha256,
            original.tests_sha256
        );
    }
    for bad in [
        NESTED.replace("child # SKIP", "child # TODO"),
        NESTED.replace("    1..1\n", ""),
        NESTED.replace("    1..1", "    1..2"),
        NESTED.replace("ok 2 - group", "ok 3 - group"),
        NESTED.replace("ok 2 - group # SKIP", "not ok 2 - group"),
        NESTED.replace("ok 1 - child", "ok 1 - different"),
        NESTED.replace("    # Subtest: child", "        # Subtest: child"),
        NESTED.replace("type: 'suite'", "type: 'test'"),
    ] {
        assert!(check(&bad, 0).is_err(), "{bad}");
    }
}

#[test]
fn incomplete_duplicate_or_inconsistent_evidence_never_qualifies() {
    for bad in [
        OK.trim_end().to_owned(),
        OK.replace("TAP version 13", "TAP version 12"),
        OK.replace("  ...\n", ""),
        OK.replace("  ---\n", ""),
        OK.replace("  ...\n", "  failureType: 'testCodeFailure'\n  ...\n"),
        OK.replace("duration_ms: 1.5", "duration_ms: NaN"),
        OK.replace("# duration_ms 3", "# duration_ms 1e999"),
        OK.replace("# duration_ms 3", ""),
        OK.replace("1..1", "1..2"),
        OK.replace("# tests 1", "# tests 18446744073709551616"),
        OK.replace("# tests 1", "# tests 0"),
        OK.replace("# todo 0", "# todo 1"),
        OK.replace("# cancelled 0", "# cancelled 1"),
        OK.replace("ok 1 - case", "ok 1 - case # SKIP"),
        format!("{OK}{OK}"),
        format!("ok 2 - hidden\n{OK}"),
        format!("{OK}    # tests 1\n"),
        format!("{OK}# Subtest: other\n"),
        format!("{OK}Bail out!\n"),
    ] {
        assert!(check(&bad, 0).is_err(), "{bad}");
    }
    assert!(check(&failure().replace("  ...\n1..1", "1..1"), 1).is_err());
    for exit in [-1, 1, 2] {
        assert!(check(OK, exit).is_err());
    }
    for exit in [-1, 0, 2] {
        assert!(check(&failure(), exit).is_err());
    }
    let cancelled = failure().replace("# fail 1\n# cancelled 0", "# fail 0\n# cancelled 1");
    assert!(check(&cancelled, 1).is_err());
}

#[test]
fn rejects_synthetic_file_pass_empty_or_all_skipped() {
    let empty = String::from(
        "TAP version 13\n1..0\n# tests 0\n# suites 0\n# pass 0\n# fail 0\n# cancelled 0\n# skipped 0\n# todo 0\n# duration_ms 3\n",
    );
    for no_tests in [
        empty,
        OK.replace("case", r"checks\\spec.mjs"),
        OK.replace("case", "checks/spec.mjs"),
        OK.replace("case", "CHECKS/SPEC.mjs"),
        OK.replace("ok 1 - case", "ok 1 - case # TODO")
            .replace("# pass 1", "# pass 0")
            .replace("# todo 0", "# todo 1"),
    ] {
        assert_eq!(
            check(&no_tests, 0).expect_err("no execution"),
            "No confirmed executed Node tests."
        );
    }
}

#[test]
fn diagnostics_are_private_and_bounded_but_hashes_bind_full_names() {
    let safe = failure().replace("first", r"D:\copy\a D:\\copy\\b D:/copy/c");
    let report = check(&safe, 1).expect("paths");
    assert!(report.summary.ends_with(r".\a .\\b ./c"));
    let extended = parse(
        safe.as_bytes(),
        1,
        "spec.mjs",
        Path::new(r"\\?\D:\copy"),
        &mut 0,
    )
    .expect("verbatim path");
    assert_eq!(report.summary, extended.summary);
    let private = failure()
        .replace("first", "authorization: secret")
        .replace("case", "api_key=private");
    let redacted = check(&private, 1).expect("redacted");
    assert_eq!(
        redacted.summary,
        "[REDACTED]\ncode: 'ERR_ASSERTION'\n[REDACTED]"
    );
    let large = failure()
        .replace("case", &"测".repeat(300))
        .replace("first", &"试".repeat(300));
    let bounded = check(&large, 1).expect("clipped at UTF-8 boundaries");
    assert!(bounded.summary.len() <= 400);
    assert_ne!(bounded.tests_sha256, redacted.tests_sha256);
    let root = Path::new(".");
    assert!(parse(&[0xff], 0, "spec.mjs", root, &mut 0).is_err());
    let oversized = format!("{}{OK}", "\n".repeat(2 * 1024 * 1024));
    assert_eq!(
        check(&oversized, 0).expect_err("stderr budget"),
        "Node TAP exceeds 2 MiB."
    );
}

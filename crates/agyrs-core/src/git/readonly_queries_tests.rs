use super::{HARDENED_GIT_BASE_ARGS, harden_git_exec_args, validate_readonly_git_args};

#[test]
fn readonly_ref_and_range_queries_preserve_argv_and_diff_guards() {
    for (query, expected) in [
        (
            "git -P for-each-ref --sort=-committerdate --count 5 --format='%(refname:short) %(subject)' refs/heads",
            vec![
                "for-each-ref",
                "--sort=-committerdate",
                "--count",
                "5",
                "--format=%(refname:short) %(subject)",
                "refs/heads",
            ],
        ),
        (
            "for-each-ref --merged HEAD --points-at=HEAD --contains=HEAD",
            vec![
                "for-each-ref",
                "--merged",
                "HEAD",
                "--points-at=HEAD",
                "--contains=HEAD",
            ],
        ),
        (
            "name-rev --tags --name-only --always HEAD",
            vec!["name-rev", "--tags", "--name-only", "--always", "HEAD"],
        ),
        (
            "cherry -v --abbrev=8 main HEAD",
            vec!["cherry", "-v", "--abbrev=8", "main", "HEAD"],
        ),
        ("count-objects -vH", vec!["count-objects", "-vH"]),
        (
            "range-diff --no-dual-color --creation-factor=80 main..topic main..HEAD -- src/lib.rs",
            vec![
                "range-diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-dual-color",
                "--creation-factor=80",
                "main..topic",
                "main..HEAD",
                "--",
                "src/lib.rs",
            ],
        ),
        (
            "range-diff --no-ext-diff --no-textconv main...HEAD",
            vec![
                "range-diff",
                "--no-ext-diff",
                "--no-textconv",
                "main...HEAD",
            ],
        ),
        (
            "reflog",
            vec!["reflog", "show", "--no-ext-diff", "--no-textconv"],
        ),
        (
            "reflog -n 2 --date=iso HEAD",
            vec![
                "reflog",
                "show",
                "--no-ext-diff",
                "--no-textconv",
                "-n",
                "2",
                "--date=iso",
                "HEAD",
            ],
        ),
        (
            "reflog show -3 --oneline main",
            vec![
                "reflog",
                "show",
                "--no-ext-diff",
                "--no-textconv",
                "-3",
                "--oneline",
                "main",
            ],
        ),
        ("reflog list", vec!["reflog", "list"]),
        (
            "reflog exists refs/heads/main",
            vec!["reflog", "exists", "refs/heads/main"],
        ),
    ] {
        let validated =
            validate_readonly_git_args(query).unwrap_or_else(|err| panic!("{query}: {err}"));
        let args = harden_git_exec_args(&validated);
        assert!(args.iter().any(|arg| arg == "core.editor=false"));
        assert_eq!(
            &args[HARDENED_GIT_BASE_ARGS.len()..],
            expected.as_slice(),
            "{query}"
        );
    }
}

#[test]
fn readonly_ref_and_range_queries_reject_unsafe_or_ambiguous_options() {
    for command in [
        "for-each-ref",
        "name-rev",
        "cherry",
        "range-diff",
        "count-objects",
        "reflog show",
    ] {
        for flag in [
            "--config=x",
            "--conf=x",
            "--output=x",
            "--out",
            "--ext-d",
            "--textconv",
            "--textc",
            "--stdin",
            "--std",
            "-Ofile",
            "--no-ind",
            "-c",
            "&&",
        ] {
            let query = format!("git --no-pager {command} {flag}");
            assert!(validate_readonly_git_args(&query).is_err(), "{query}");
        }
    }
    for query in [
        "for-each-ref --format -- --output=x",
        "for-each-ref --sort -- --ext-diff",
        "for-each-ref --count -- --textconv",
        "name-rev --annotate-stdin",
        "name-rev --annotate",
        "name-rev --refs -- --output=x",
        "cherry-pick HEAD",
        "count-objects -vX",
        "range-diff -wOfile HEAD...main",
        "range-diff --creation-factor -- --output=x",
        "range-diff --diff-merges -- --ext-diff",
        "reflog list --all",
        "reflog exists",
        "reflog exists ../other",
        "reflog exists --all",
        "reflog exists HEAD delete",
        "reflog --reverse",
        "reflog show --reverse HEAD",
        "reflog show --expire=now",
        "reflog show --updateref",
        "reflog -n -- --output=x",
        "reflog -n1 --rewrite",
        "reflog show --format -- --textconv",
        "reflog show --show-signature",
    ] {
        assert!(validate_readonly_git_args(query).is_err(), "{query}");
    }
    for action in ["expire", "delete", "drop", "write", "rewrite", "unknown"] {
        for len in 1..=action.len() {
            for prefix in ["reflog", "reflog --all", "reflog -n 1", "reflog --"] {
                let query = format!("{prefix} {} HEAD@{{0}}", &action[..len]);
                assert!(validate_readonly_git_args(&query).is_err(), "{query}");
            }
        }
    }
}

#[test]
fn stash_list_injects_no_ext_diff_and_no_textconv_guards() {
    let args = harden_git_exec_args(&["stash".into(), "list".into(), "-p".into()]);
    let list_pos = args
        .iter()
        .position(|arg| arg == "list")
        .expect("stash list subcommand");
    assert_eq!(
        args.get(list_pos + 1).map(String::as_str),
        Some("--no-ext-diff"),
        "{args:?}"
    );
    assert_eq!(
        args.get(list_pos + 2).map(String::as_str),
        Some("--no-textconv"),
        "{args:?}"
    );
    assert_eq!(
        args.get(list_pos + 3).map(String::as_str),
        Some("-p"),
        "{args:?}"
    );
}

//! Exact read-only options for ref, object and range queries. Git also accepts
//! shortened long options, so unknown spellings must fail closed.

enum Operand {
    Flag,
    Optional,
    Required,
    Number,
}

fn option(command: &str, name: &str) -> Option<Operand> {
    use Operand::{Flag, Number, Optional, Required};
    Some(match (command, name) {
        ("for-each-ref", "--ignore-case" | "--include-root-refs" | "--omit-empty") => Flag,
        ("for-each-ref", "--contains" | "--no-contains" | "--merged" | "--no-merged") => Optional,
        ("for-each-ref", "--count") => Number,
        ("for-each-ref", "--format" | "--points-at" | "--sort" | "--start-after") => Required,
        ("for-each-ref" | "name-rev", "--exclude") => Required,
        ("name-rev", "--refs") => Required,
        (
            "name-rev",
            "--name-only" | "--tags" | "--all" | "--always" | "--undefined" | "--no-undefined",
        ) => Flag,
        ("cherry" | "count-objects", "-v" | "--verbose") => Flag,
        ("count-objects", "-H" | "-vH" | "-Hv" | "--human-readable") => Flag,
        ("cherry" | "range-diff" | "reflog", "--abbrev") => Optional,
        ("cherry" | "range-diff" | "reflog", "--no-abbrev") => Flag,
        ("for-each-ref" | "range-diff" | "reflog", "--color") => Optional,
        ("for-each-ref" | "range-diff" | "reflog", "--no-color") => Flag,
        ("range-diff", "--creation-factor") => Number,
        ("range-diff", "--diff-merges") => Required,
        ("range-diff", "--dual-color" | "--no-dual-color" | "--left-only" | "--right-only") => Flag,
        ("range-diff" | "reflog", "--notes" | "--stat" | "--unified") => Optional,
        (
            "range-diff" | "reflog",
            "-p"
            | "-u"
            | "-s"
            | "--patch"
            | "--no-patch"
            | "--no-notes"
            | "--name-only"
            | "--name-status"
            | "--numstat"
            | "--shortstat"
            | "--summary"
            | "--compact-summary"
            | "--raw"
            | "--no-ext-diff"
            | "--no-textconv"
            | "-w"
            | "-b"
            | "--ignore-all-space"
            | "--ignore-space-change"
            | "--no-prefix",
        ) => Flag,
        ("range-diff" | "reflog", arg) if numeric_suffix(arg, "-U") => Flag,
        (
            "reflog",
            "--oneline"
            | "--all"
            | "--abbrev-commit"
            | "--no-abbrev-commit"
            | "--relative-date"
            | "--no-decorate"
            | "-i"
            | "--regexp-ignore-case",
        ) => Flag,
        ("reflog", "--pretty" | "--decorate") => Optional,
        ("reflog", "-n" | "--max-count" | "--skip") => Number,
        (
            "reflog",
            "--format" | "--date" | "--since" | "--until" | "--after" | "--before" | "--grep"
            | "--grep-reflog" | "--author" | "--committer",
        ) => Required,
        ("reflog", arg) if numeric_suffix(arg, "-n") || numeric_suffix(arg, "-") => Flag,
        _ => return None,
    })
}

fn numeric_suffix(arg: &str, prefix: &str) -> bool {
    arg.strip_prefix(prefix)
        .is_some_and(|tail| !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))
}

fn valid_ref(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with(['-', '/'])
        && !arg.contains("..")
        && !arg.contains(['\\', ':'])
        && !arg.chars().any(char::is_control)
}

pub(super) fn validate(command: &str, rest: &[String]) -> Result<(), String> {
    let mut args = rest;
    let mut implicit_show = false;
    if command == "reflog" {
        match rest.first().map(String::as_str) {
            Some("list") if rest.len() == 1 => return Ok(()),
            Some("exists") if rest.len() == 2 && valid_ref(&rest[1]) => return Ok(()),
            Some("list" | "exists") => {
                return Err("Expected 'reflog list' or 'reflog exists <ref>'".into());
            }
            Some("show") => args = &rest[1..],
            _ => implicit_show = true,
        }
    }
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" && command != "count-objects" {
            if implicit_show || (command == "range-diff" && iter.any(|path| path.starts_with('-')))
            {
                return Err(format!(
                    "Ambiguous separator in read-only git {command} query"
                ));
            }
            break;
        }
        if !arg.starts_with('-') && command != "count-objects" {
            if implicit_show
                && !matches!(arg.as_str(), "HEAD" | "@")
                && !arg.starts_with("refs/")
                && !arg.starts_with("HEAD@{")
                && !arg.starts_with("@{")
            {
                return Err("Read-only git reflog allows show [ref], list or exists <ref>".into());
            }
            continue;
        }
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(key, value)| (key, Some(value)));
        let allowed = match option(command, name) {
            Some(Operand::Flag) => inline.is_none(),
            Some(Operand::Optional) => true,
            Some(Operand::Number) => inline
                .or_else(|| iter.next().map(String::as_str))
                .is_some_and(|value| {
                    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
                }),
            Some(Operand::Required) => {
                // Never let an option consume the separator and turn pathspecs back into flags.
                let value = inline.or_else(|| iter.next().map(String::as_str));
                value.is_some_and(|v| {
                    !v.is_empty()
                        && (inline.is_some()
                            || !v.starts_with('-')
                            || (name == "--sort" && !v.starts_with("--")))
                })
            }
            None => false,
        };
        if !allowed {
            return Err(format!(
                "Flag '{arg}' is not allowed or lacks a value in read-only git {command} query"
            ));
        }
    }
    Ok(())
}

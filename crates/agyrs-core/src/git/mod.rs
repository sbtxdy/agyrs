//! Read-only git argument validation and hardened argument construction.

mod config_guard;
mod diff_path;
mod readonly_queries;
#[cfg(test)]
mod readonly_queries_tests;

pub use crate::process::{
    ExecOutput, RawExecOutput, exec_binary_async, exec_binary_raw_async, find_windows_git_bash,
};
pub use config_guard::{
    HARDENED_GIT_BASE_ARGS, NON_INTERACTIVE_GIT_ENV, ResolvedGitDirs, build_hardened_git_args,
    exec_hardened_git_async, exec_hardened_git_capture, exec_hardened_git_raw_async,
    hardened_git_env_for_dir, read_bounded_utf8_file, resolve_git_dirs_from_entry,
};
pub use diff_path::{parse_diff_git_header, strip_ab_prefix, unquote_git_path};

const READONLY_GIT_SUBCOMMANDS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "branch",
    "rev-parse",
    "ls-files",
    "blame",
    "shortlog",
    "describe",
    "tag",
    "remote",
    "stash",
    "worktree",
    "rev-list",
    "ls-tree",
    "diff-tree",
    "merge-base",
    "show-ref",
    "check-ignore",
    "grep",
    "cat-file",
    "for-each-ref",
    "name-rev",
    "cherry",
    "range-diff",
    "count-objects",
    "reflog",
];

const FORBIDDEN_GIT_GLOBAL_FLAGS: &[&str] = &[
    "--config",
    "--config-env",
    "--output",
    "--ext-diff",
    "--textconv",
];

pub fn tokenize_args(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '\\'
                    && let Some(&next) = chars.get(i + 1)
                    && (next == '"' || next == '\\')
                {
                    current.push(next);
                    i += 2;
                    continue;
                }
                if ch == '"' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            _ => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                } else if ch.is_whitespace() {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                } else {
                    current.push(ch);
                }
            }
        }
        i += 1;
    }

    if quote.is_some() {
        return Err("Unterminated quote in git query".to_string());
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    Ok(tokens)
}

// Git accepts abbreviated long options, including the --name=value form.
fn matches_long_option(arg: &str, options: &[&str]) -> bool {
    let name = arg.split_once('=').map_or(arg, |(name, _)| name);
    name.starts_with("--") && name.len() > 2 && options.iter().any(|opt| opt.starts_with(name))
}

fn validate_global_rest(subcmd: &str, rest: &[String]) -> Result<(), String> {
    for arg in rest {
        if arg == "--" {
            break;
        }
        if matches!(arg.as_str(), "&&" | "||" | ";" | "|") {
            return Err(format!(
                "Shell operator '{arg}' is not supported in git queries; split chained commands into separate batch_search queries"
            ));
        }
        // These commands resolve the exact --text flag before --textconv abbreviations.
        if arg == "--text" && matches!(subcmd, "diff" | "log" | "show" | "grep") {
            continue;
        }
        if matches_long_option(arg, FORBIDDEN_GIT_GLOBAL_FLAGS) {
            return Err(format!(
                "Flag '{arg}' is not allowed in read-only git query"
            ));
        }
    }
    Ok(())
}

fn validate_diff_args(rest: &[String]) -> Result<(), String> {
    for arg in rest.iter().take_while(|arg| *arg != "--") {
        if matches_long_option(arg, &["--no-index"]) {
            return Err(format!(
                "Flag '{arg}' is not allowed in read-only git diff query"
            ));
        }
    }
    Ok(())
}

fn validate_blame_args(rest: &[String]) -> Result<(), String> {
    for arg in rest.iter().take_while(|arg| *arg != "--") {
        // The exact --ignore-rev takes a revision. -L consumes its own range.
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        let file_option = name != "--ignore-rev"
            && matches_long_option(arg, &["--contents", "--ignore-revs-file"]);
        let rev_file = arg.strip_prefix('-').is_some_and(|short| {
            !short.starts_with('-') && short.chars().take_while(|&c| c != 'L').any(|c| c == 'S')
        });
        if file_option || rev_file {
            return Err(format!(
                "Flag '{arg}' is not allowed in read-only git blame query"
            ));
        }
    }
    Ok(())
}

/// Blocks mutating flags and bare positional args (which create branches/tags) while allowing
/// normal read-only listing/filtering queries (e.g. `branch -a`, `tag -n 5`, `tag -l 'v*'`).
fn validate_branch_or_tag_args(subcmd: &str, rest: &[String]) -> Result<(), String> {
    let mut allows_positionals = false;
    let mut skip_next = false;
    let mut skip_next_if_non_flag = false;
    let mut skip_next_if_digits = false;

    for arg in rest {
        if skip_next {
            skip_next = false;
            continue;
        }
        if skip_next_if_digits {
            skip_next_if_digits = false;
            if arg.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
        }
        if skip_next_if_non_flag {
            skip_next_if_non_flag = false;
            if !arg.starts_with('-') {
                continue;
            }
        }
        if arg == "--" {
            if !allows_positionals {
                return Err(format!(
                    "Positional {subcmd} arguments are only allowed with --list in read-only mode"
                ));
            }
            break;
        }
        if arg.starts_with("--") {
            let (flag_name, has_eq) = match arg.split_once('=') {
                Some((k, _)) => (k, true),
                None => (arg.as_str(), false),
            };
            // Strict exact allowlist of read-only `--` options so any Git `parse-options`
            // abbreviation of a mutating flag (e.g. `--unset-up`, `--edit-descr`, `--for`,
            // `--del`, `--tra`, `--no-tra`) is rejected regardless of length or `=` suffix.
            let is_allowed_no_value = match subcmd {
                "branch" => matches!(
                    flag_name,
                    "--list"
                        | "--all"
                        | "--remotes"
                        | "--show-current"
                        | "--verbose"
                        | "--no-verbose"
                        | "--quiet"
                        | "--no-quiet"
                        | "--ignore-case"
                        | "--no-ignore-case"
                        | "--omit-empty"
                        | "--no-omit-empty"
                        | "--no-color"
                        | "--no-column"
                        | "--no-abbrev"
                        | "--no-sort"
                        | "--no-points-at"
                        | "--no-format"
                ),
                "tag" => matches!(
                    flag_name,
                    "--list"
                        | "--verify"
                        | "--ignore-case"
                        | "--no-ignore-case"
                        | "--omit-empty"
                        | "--no-omit-empty"
                        | "--no-color"
                        | "--no-column"
                        | "--no-sort"
                        | "--no-points-at"
                        | "--no-format"
                ),
                _ => false,
            };
            let is_allowed_opt_eq_only = matches!(flag_name, "--color" | "--column")
                || (subcmd == "branch" && flag_name == "--abbrev");
            let is_allowed_opt_next_non_flag = matches!(flag_name, "--merged" | "--no-merged");
            let is_allowed_value = matches!(
                flag_name,
                "--contains" | "--no-contains" | "--points-at" | "--sort" | "--format"
            );

            if !((is_allowed_no_value && !has_eq)
                || is_allowed_opt_eq_only
                || is_allowed_opt_next_non_flag
                || is_allowed_value)
            {
                return Err(format!(
                    "Flag '{arg}' is not allowed in read-only git {subcmd} query"
                ));
            }
            if matches!(
                flag_name,
                "--list"
                    | "--verify"
                    | "--merged"
                    | "--no-merged"
                    | "--contains"
                    | "--no-contains"
                    | "--points-at"
            ) {
                allows_positionals = true;
            }
            if !has_eq {
                if is_allowed_value {
                    skip_next = true;
                } else if is_allowed_opt_next_non_flag {
                    skip_next_if_non_flag = true;
                }
            }
        } else if let Some(short) = arg.strip_prefix('-')
            && !short.is_empty()
        {
            for (idx, ch) in short.char_indices() {
                if subcmd == "tag" && ch == 'n' {
                    let tail = &short[idx + ch.len_utf8()..];
                    if tail.chars().all(|c| c.is_ascii_digit()) {
                        allows_positionals = true;
                        if tail.is_empty() {
                            skip_next_if_digits = true;
                        }
                        break;
                    }
                    return Err(format!(
                        "Flag '{arg}' is not allowed in read-only git {subcmd} query"
                    ));
                }
                let is_allowed_short = match subcmd {
                    "branch" => matches!(ch, 'v' | 'q' | 'r' | 'a' | 'l' | 'i'),
                    "tag" => matches!(ch, 'l' | 'v' | 'i'),
                    _ => false,
                };
                if !is_allowed_short {
                    return Err(format!(
                        "Mutating flag '{arg}' is not allowed in read-only git {subcmd} query"
                    ));
                }
                if ch == 'l' || (subcmd == "tag" && ch == 'v') {
                    allows_positionals = true;
                }
            }
        } else if !allows_positionals {
            return Err(format!(
                "Positional {subcmd} argument '{arg}' is only allowed with --list in read-only mode"
            ));
        }
    }
    Ok(())
}

fn validate_remote_args(rest: &[String]) -> Result<(), String> {
    for arg in rest {
        if arg.starts_with('-') {
            continue;
        }
        return match arg.as_str() {
            "show" | "get-url" => Ok(()),
            other => Err(format!(
                "Mutating git remote subcommand '{other}' is not allowed"
            )),
        };
    }
    Ok(())
}

fn validate_stash_args(rest: &[String]) -> Result<(), String> {
    match rest.first().map(String::as_str) {
        Some("list" | "show") => Ok(()),
        other => Err(format!(
            "Git stash only allows read-only subcommands (list, show); got '{}'",
            other.unwrap_or("(none)")
        )),
    }
}

fn validate_worktree_args(rest: &[String]) -> Result<(), String> {
    if rest.first().map(String::as_str) != Some("list") {
        return Err(format!(
            "Git worktree only allows read-only 'list' subcommand; got '{}'",
            rest.first().map(String::as_str).unwrap_or("(none)")
        ));
    }
    Ok(())
}

fn validate_cat_file_args(rest: &[String]) -> Result<(), String> {
    for arg in rest {
        if arg == "--" {
            break;
        }
        if arg.starts_with('-')
            && !matches!(
                arg.as_str(),
                "-t" | "-s"
                    | "-p"
                    | "-e"
                    | "--allow-unknown-type"
                    | "--use-mailmap"
                    | "--no-use-mailmap"
                    | "--mailmap"
                    | "--no-mailmap"
            )
        {
            return Err(format!(
                "Flag '{arg}' is not allowed in read-only git cat-file query"
            ));
        }
    }
    Ok(())
}

fn is_grep_inline_numeric(tail: &str) -> bool {
    if tail.is_empty() {
        return false;
    }
    let digits = tail
        .strip_suffix(['k', 'K', 'm', 'M', 'g', 'G'])
        .unwrap_or(tail);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn is_grep_separate_numeric(val: &str) -> bool {
    let body = val.strip_prefix(['+', '-']).unwrap_or(val);
    is_grep_inline_numeric(body)
}

fn validate_grep_args(rest: &[String]) -> Result<(), String> {
    let mut expect_pattern_value = false;
    let mut expect_numeric_value = false;

    for arg in rest {
        if expect_pattern_value {
            expect_pattern_value = false;
            continue;
        }
        if expect_numeric_value {
            if !is_grep_separate_numeric(arg) {
                return Err(format!(
                    "Invalid numeric value '{arg}' in read-only git grep query"
                ));
            }
            expect_numeric_value = false;
            continue;
        }
        if arg == "--" {
            break;
        }
        if arg.starts_with("--") {
            let (flag_name, eq_rhs) = match arg.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (arg.as_str(), None),
            };
            if flag_name.starts_with("--op")
                || flag_name.starts_with("--no-ind")
                || flag_name.starts_with("--textc")
                || flag_name.starts_with("--ext-")
                || matches!(flag_name, "--file" | "--fil" | "--fi")
            {
                return Err(format!(
                    "Flag '{arg}' is not allowed in read-only git grep query"
                ));
            }
            if matches!(
                flag_name,
                "--context"
                    | "--before-context"
                    | "--after-context"
                    | "--max-count"
                    | "--max-depth"
                    | "--threads"
            ) {
                if let Some(rhs) = eq_rhs {
                    if !is_grep_separate_numeric(rhs) {
                        return Err(format!(
                            "Invalid numeric value '{rhs}' for '{flag_name}' in read-only git grep query"
                        ));
                    }
                } else {
                    expect_numeric_value = true;
                }
            } else if flag_name == "--regexp" && eq_rhs.is_none() {
                expect_pattern_value = true;
            }
        } else if let Some(short) = arg.strip_prefix('-') {
            if short.is_empty() {
                return Err("Flag '-' is not allowed in read-only git grep query".to_string());
            }
            for (idx, ch) in short.char_indices() {
                match ch {
                    'v'
                    | 'i'
                    | 'w'
                    | 'a'
                    | 'I'
                    | 'r'
                    | 'E'
                    | 'G'
                    | 'F'
                    | 'P'
                    | 'n'
                    | 'h'
                    | 'H'
                    | 'l'
                    | 'L'
                    | 'z'
                    | 'o'
                    | 'c'
                    | 'p'
                    | 'W'
                    | 'q'
                    | '0'..='9' => {}
                    'e' => {
                        let tail = &short[idx + ch.len_utf8()..];
                        if tail.is_empty() {
                            expect_pattern_value = true;
                        }
                        break;
                    }
                    'A' | 'B' | 'C' | 'm' => {
                        let tail = &short[idx + ch.len_utf8()..];
                        if tail.is_empty() {
                            expect_numeric_value = true;
                        } else if !is_grep_inline_numeric(tail) {
                            return Err(format!(
                                "Flag '{arg}' has invalid numeric tail '{tail}' in read-only git grep query"
                            ));
                        }
                        break;
                    }
                    _ => {
                        return Err(format!(
                            "Flag '{arg}' is not allowed in read-only git grep query"
                        ));
                    }
                }
            }
        }
    }

    if expect_pattern_value || expect_numeric_value {
        return Err("Missing operand value for flag in read-only git grep query".to_string());
    }
    Ok(())
}

fn validate_rev_list_args(rest: &[String]) -> Result<(), String> {
    for arg in rest {
        if arg == "--" {
            break;
        }
        if arg.starts_with("--") {
            let flag_name = arg.split('=').next().unwrap_or(arg.as_str());
            if flag_name.starts_with("--std")
                || flag_name.starts_with("--textc")
                || flag_name.starts_with("--ext-d")
            {
                return Err(format!(
                    "Flag '{arg}' is not allowed in read-only git rev-list query"
                ));
            }
        }
    }
    Ok(())
}

pub fn validate_readonly_git_args(pattern: &str) -> Result<Vec<String>, String> {
    let raw_tokens = tokenize_args(pattern.trim())?;
    let mut tokens: &[String] = if raw_tokens.first().map(String::as_str) == Some("git") {
        &raw_tokens[1..]
    } else {
        &raw_tokens
    };
    while tokens
        .first()
        .is_some_and(|t| matches!(t.as_str(), "--no-pager" | "-P"))
    {
        tokens = &tokens[1..];
    }
    let Some(subcmd) = tokens.first() else {
        return Err(
            "Empty git query. Example: 'status --short' or 'log -n 5 --oneline'".to_string(),
        );
    };
    if subcmd.starts_with('-') {
        return Err(format!(
            "Git query must start with a read-only subcommand (got '{subcmd}')"
        ));
    }
    if !READONLY_GIT_SUBCOMMANDS.contains(&subcmd.as_str()) {
        return Err(format!(
            "Git subcommand '{subcmd}' is not allowed in batch_search (read-only only: {})",
            READONLY_GIT_SUBCOMMANDS.join(", ")
        ));
    }

    let rest = &tokens[1..];
    validate_global_rest(subcmd, rest)?;
    match subcmd.as_str() {
        "diff" => validate_diff_args(rest)?,
        "blame" => validate_blame_args(rest)?,
        "branch" | "tag" => validate_branch_or_tag_args(subcmd, rest)?,
        "remote" => validate_remote_args(rest)?,
        "stash" => validate_stash_args(rest)?,
        "worktree" => validate_worktree_args(rest)?,
        "cat-file" => validate_cat_file_args(rest)?,
        "grep" => validate_grep_args(rest)?,
        "rev-list" => validate_rev_list_args(rest)?,
        "for-each-ref" | "name-rev" | "cherry" | "range-diff" | "count-objects" | "reflog" => {
            readonly_queries::validate(subcmd, rest)?;
        }
        _ => {}
    }

    Ok(tokens.to_vec())
}

fn harden_shortlog_args(rest: &[String]) -> Vec<String> {
    let mut has_rev = false;
    let mut expect_val = false;
    let mut dash_dash_idx = None;
    for (i, a) in rest.iter().enumerate() {
        if expect_val {
            expect_val = false;
            continue;
        }
        if a == "--" {
            dash_dash_idx = Some(i);
            break;
        }
        if a.starts_with('-') {
            let flag_name = a.split('=').next().unwrap_or(a);
            if matches!(
                flag_name,
                "--all" | "--branches" | "--tags" | "--remotes" | "--glob" | "--stdin"
            ) {
                has_rev = true;
            } else if !a.contains('=')
                && matches!(
                    flag_name,
                    "--group"
                        | "--format"
                        | "--since"
                        | "--after"
                        | "--until"
                        | "--before"
                        | "--author"
                        | "--committer"
                        | "--grep"
                        | "--max-count"
                        | "--skip"
                )
            {
                expect_val = true;
            }
            continue;
        }
        has_rev = true;
    }

    let mut out = Vec::with_capacity(rest.len() + 1);
    if has_rev {
        out.extend(rest.iter().cloned());
    } else if let Some(idx) = dash_dash_idx {
        out.extend(rest[..idx].iter().cloned());
        out.push("HEAD".to_string());
        out.extend(rest[idx..].iter().cloned());
    } else {
        out.extend(rest.iter().cloned());
        out.push("HEAD".to_string());
    }
    out
}

fn has_leading_guard_flag(args: &[String], flag: &str) -> bool {
    args.iter()
        .take_while(|a| matches!(a.as_str(), "--no-ext-diff" | "--no-textconv"))
        .any(|a| a == flag)
}

fn guard_diff_options(args: &mut Vec<String>, start: usize) {
    for flag in ["--no-textconv", "--no-ext-diff"] {
        if !has_leading_guard_flag(&args[start..], flag) {
            args.insert(start, flag.to_string());
        }
    }
}

pub fn harden_git_exec_args(validated_args: &[String]) -> Vec<String> {
    let subcmd = validated_args.first().map(String::as_str).unwrap_or("");
    let rest = if validated_args.len() > 1 {
        &validated_args[1..]
    } else {
        &[]
    };
    let mut sub_args: Vec<String> = match subcmd {
        "remote" => {
            let mut v = rest.to_vec();
            if let Some(idx) = v.iter().position(|a| !a.starts_with('-'))
                && v[idx] == "show"
                && !v.iter().any(|a| a == "-n")
            {
                v.insert(idx + 1, "-n".to_string());
            }
            v
        }
        "shortlog" => harden_shortlog_args(rest),
        "diff" | "show" | "log" | "diff-tree" | "rev-list" | "range-diff" => {
            let mut v = rest.to_vec();
            guard_diff_options(&mut v, 0);
            v
        }
        "grep" => {
            let mut v = rest.to_vec();
            if !has_leading_guard_flag(&v, "--no-textconv") {
                v.insert(0, "--no-textconv".to_string());
            }
            v
        }
        "stash" | "reflog" => {
            let mut v = rest.to_vec();
            if subcmd == "reflog"
                && !matches!(
                    v.first().map(String::as_str),
                    Some("show" | "list" | "exists")
                )
            {
                // Pin shorthand to show, even if a future Git adds new reflog actions.
                v.insert(0, "show".to_string());
            }
            if v.first().map(String::as_str) == Some("show")
                || (subcmd == "stash" && v.first().map(String::as_str) == Some("list"))
            {
                guard_diff_options(&mut v, 1);
            }
            v
        }
        _ => rest.to_vec(),
    };

    let mut out: Vec<String> = HARDENED_GIT_BASE_ARGS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if subcmd == "grep" {
        out.push("-c".to_string());
        out.push("grep.fallbackToNoIndex=false".to_string());
    }
    if !subcmd.is_empty() {
        out.push(subcmd.to_string());
    }
    out.append(&mut sub_args);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn blocks_mutating_git_payloads_and_allows_readonly() {
        let mutating = [
            "commit -m evil",
            "push origin main",
            "branch new-branch",
            "branch -D main",
            "branch --delete-merged=main",
            "branch -m old new",
            "tag v1.0",
            "tag -d v1.0",
            "tag -a v1.0 -m release",
            "stash pop",
            "stash drop",
            "worktree add ../x",
            "remote add evil https://x",
            "diff --output=/tmp/x",
            "log --config=core.pager=evil",
            "status && rm -rf /",
            "-c core.pager=evil status",
        ];
        for payload in mutating {
            assert!(
                validate_readonly_git_args(payload).is_err(),
                "expected mutating git payload to be rejected: {payload}"
            );
        }
        for allowed in [
            "status --short",
            "status -v",
            "status --verbose",
            "diff",
            "diff HEAD -- Cargo.toml",
            "log -n 5 --oneline",
            "branch --list 'feat/*'",
            "branch -a",
            "tag -n 5",
            "tag -l 'v*'",
            "grep foo",
            "grep -n -- '--output' src/",
            "grep -- '||' src/",
            "rev-parse --git-dir",
        ] {
            assert!(
                validate_readonly_git_args(allowed).is_ok(),
                "expected read-only git query to be allowed: {allowed}"
            );
        }
        assert!(
            validate_readonly_git_args("diff --ext-diff").is_err(),
            "expected --ext-diff to be rejected"
        );
        assert!(
            validate_readonly_git_args("diff --textconv").is_err(),
            "expected --textconv to be rejected"
        );
    }

    #[test]
    fn readonly_diff_and_blame_reject_file_options_and_abbreviations() {
        for query in [
            "diff --no-index a b",
            "git -P diff --no-ind a b",
            "diff --no-i=a b",
            "blame --contents input -- src/lib.rs",
            "blame --cont=input src/lib.rs",
            "blame --ignore-revs-file=input src/lib.rs",
            "blame --ignore-revs-f input src/lib.rs",
            "blame -S input src/lib.rs",
            "blame -Sinput src/lib.rs",
            "blame -wSinput src/lib.rs",
            "log --conf=x",
            "status --config-e=x",
            "show --out=result",
            "diff --ext-d",
            "diff --tex",
            "diff --textc",
            "diff --text=1",
            "diff --text --textconv",
            "log --textc",
        ] {
            assert!(validate_readonly_git_args(query).is_err(), "{query}");
        }
        for query in [
            "git diff --text",
            "diff -Sneedle HEAD -- src/lib.rs",
            "diff --no-ext-diff --no-textconv -- --no-index",
            "blame -s -L 1,5 HEAD -- src/lib.rs",
            "blame -L:SomeFunction -- src/lib.rs",
            "blame --ignore-rev=HEAD -- src/lib.rs",
            "blame HEAD -- --contents",
            "blame HEAD -- -Sinput",
            "grep -- --out",
        ] {
            assert!(validate_readonly_git_args(query).is_ok(), "{query}");
        }
    }

    #[test]
    fn readonly_git_accepts_exact_text_without_enabling_textconv() {
        for subcmd in ["diff", "log", "show", "grep"] {
            let query = format!("git {subcmd} --text HEAD");
            let args = validate_readonly_git_args(&query).unwrap();
            let hardened = harden_git_exec_args(&args);
            assert!(
                hardened
                    .windows(2)
                    .any(|pair| pair == ["--no-textconv", "--text"]),
                "{hardened:?}"
            );
            for flag in ["--tex", "--text=1", "--textc", "--textconv", "--textconv=1"] {
                let query = format!("{subcmd} --text {flag} HEAD");
                assert!(validate_readonly_git_args(&query).is_err(), "{query}");
            }
        }
        assert!(validate_readonly_git_args("status --text").is_err());
        assert!(validate_readonly_git_args("grep --text needle -- --textconv").is_ok());
    }

    #[test]
    fn harden_git_exec_args_avoids_empty_diff_external_and_adds_no_ext_diff() {
        assert!(
            !HARDENED_GIT_BASE_ARGS.contains(&"diff.external="),
            "empty diff.external= breaks git diff when there are changes"
        );

        let diff_args = harden_git_exec_args(&["diff".to_string(), "HEAD".to_string()]);
        let diff_idx = diff_args.iter().position(|a| a == "diff").expect("diff");
        assert_eq!(
            diff_args.get(diff_idx + 1).map(String::as_str),
            Some("--no-ext-diff")
        );
        assert_eq!(
            diff_args.get(diff_idx + 2).map(String::as_str),
            Some("--no-textconv")
        );
        assert_eq!(
            diff_args.get(diff_idx + 3).map(String::as_str),
            Some("HEAD")
        );

        let show_args = harden_git_exec_args(&["show".to_string(), "HEAD".to_string()]);
        let show_idx = show_args.iter().position(|a| a == "show").expect("show");
        assert_eq!(
            show_args.get(show_idx + 1).map(String::as_str),
            Some("--no-ext-diff")
        );
        assert_eq!(
            show_args.get(show_idx + 2).map(String::as_str),
            Some("--no-textconv")
        );

        let stash_args =
            harden_git_exec_args(&["stash".to_string(), "show".to_string(), "-p".to_string()]);
        let stash_idx = stash_args.iter().position(|a| a == "stash").expect("stash");
        assert_eq!(
            stash_args.get(stash_idx + 1).map(String::as_str),
            Some("show")
        );
        assert_eq!(
            stash_args.get(stash_idx + 2).map(String::as_str),
            Some("--no-ext-diff")
        );
        assert_eq!(
            stash_args.get(stash_idx + 3).map(String::as_str),
            Some("--no-textconv")
        );

        // Cover log, diff-tree, remote show -n, shortlog HEAD placement, and flag idempotence.
        for sub in ["log", "diff-tree"] {
            let args = harden_git_exec_args(&[sub.to_string(), "HEAD".to_string()]);
            let idx = args.iter().position(|a| a == sub).expect(sub);
            assert_eq!(args.get(idx + 1).map(String::as_str), Some("--no-ext-diff"));
            assert_eq!(args.get(idx + 2).map(String::as_str), Some("--no-textconv"));
        }
        let dedup = harden_git_exec_args(&[
            "diff".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "HEAD".to_string(),
        ]);
        assert_eq!(dedup.iter().filter(|a| *a == "--no-ext-diff").count(), 1);
        assert_eq!(dedup.iter().filter(|a| *a == "--no-textconv").count(), 1);

        let remote_show = harden_git_exec_args(&[
            "remote".to_string(),
            "show".to_string(),
            "origin".to_string(),
        ]);
        let rs_idx = remote_show
            .iter()
            .position(|a| a == "show")
            .expect("remote show");
        assert_eq!(remote_show.get(rs_idx + 1).map(String::as_str), Some("-n"));

        let shortlog = harden_git_exec_args(&[
            "shortlog".to_string(),
            "-sn".to_string(),
            "--".to_string(),
            "src/".to_string(),
        ]);
        let dd_idx = shortlog.iter().position(|a| a == "--").expect("--");
        assert_eq!(shortlog.get(dd_idx - 1).map(String::as_str), Some("HEAD"));
    }

    #[test]
    fn strips_leading_readonly_no_pager_flags_before_subcommand() {
        assert_eq!(
            validate_readonly_git_args("git --no-pager log -n 5").expect("git --no-pager log"),
            vec!["log", "-n", "5"]
        );
        assert_eq!(
            validate_readonly_git_args("--no-pager status --short").expect("--no-pager status"),
            vec!["status", "--short"]
        );
        assert_eq!(
            validate_readonly_git_args("git -P diff HEAD").expect("git -P diff"),
            vec!["diff", "HEAD"]
        );
        assert_eq!(
            validate_readonly_git_args("-P --no-pager log -n 3 --oneline")
                .expect("repeated leading no-pager flags"),
            vec!["log", "-n", "3", "--oneline"]
        );
        assert_eq!(
            validate_readonly_git_args("git --no-pager -P status").expect("git --no-pager -P"),
            vec!["status"]
        );

        for rejected in [
            "git --no-pager",
            "-P",
            "--no-pager -P",
            "git --no-pager -c core.pager=evil status",
            "git --no-pager commit -m evil",
            "--no-pager -C /tmp status",
            "git -p log -n 3",
            "git --no-pager=1 status",
        ] {
            assert!(
                validate_readonly_git_args(rejected).is_err(),
                "expected query to be rejected: {rejected}"
            );
        }
    }

    #[test]
    fn hardens_cat_file_grep_and_rev_list_flags_and_exec_args() {
        for allowed in [
            "cat-file -p HEAD:Cargo.toml",
            "cat-file -t HEAD",
            "cat-file -s HEAD",
            "cat-file -e HEAD",
            "cat-file --use-mailmap --allow-unknown-type -p HEAD",
            "grep -n foo",
            "grep -cn foo",
            "grep -e -pattern src/",
            "grep --regexp=-pattern src/",
            "grep -m 5 foo",
            "grep -m5k foo",
            "grep -C 3 --max-count=10 foo",
            "grep -- '--open-files-in-pager' src/",
            "rev-list --count HEAD",
            "rev-list -n 10 main..HEAD",
        ] {
            assert!(
                validate_readonly_git_args(allowed).is_ok(),
                "expected read-only query to be allowed: {allowed}"
            );
        }

        for rejected in [
            "cat-file --t HEAD",
            "cat-file --textconv HEAD:a",
            "cat-file --filters HEAD:a",
            "cat-file --batch",
            "cat-file --batch-check",
            "cat-file --path=a -p HEAD:a",
            "cat-file -pt HEAD:a",
            "cat-file --buffer -p HEAD:a",
            "grep -O foo",
            "grep --open-files-in-pager foo",
            "grep --op foo",
            "grep --no-index foo",
            "grep --no-ind foo",
            "grep --textconv foo",
            "grep --textc foo",
            "grep -f secret.txt foo",
            "grep --file=secret.txt foo",
            "grep --fil secret.txt foo",
            "grep -m0xf foo",
            "grep -m -0xf foo",
            "grep --max-count=0xf foo",
            "grep --ext-grep foo",
            "grep -x foo",
            "grep - foo",
            "grep -e",
            "rev-list --stdin",
            "rev-list --std",
            "rev-list --textconv HEAD",
            "rev-list --textc HEAD",
            "rev-list --ext-diff HEAD",
            "rev-list --ext-d HEAD",
        ] {
            assert!(
                validate_readonly_git_args(rejected).is_err(),
                "expected unsafe query to be rejected: {rejected}"
            );
        }

        let grep_exec =
            harden_git_exec_args(&["grep".to_string(), "-cn".to_string(), "foo".to_string()]);
        let grep_idx = grep_exec.iter().position(|a| a == "grep").expect("grep");
        assert!(grep_idx >= 2);
        assert_eq!(grep_exec[grep_idx - 2], "-c");
        assert_eq!(grep_exec[grep_idx - 1], "grep.fallbackToNoIndex=false");
        assert_eq!(grep_exec[grep_idx + 1], "--no-textconv");

        let rev_list_exec = harden_git_exec_args(&[
            "rev-list".to_string(),
            "--count".to_string(),
            "HEAD".to_string(),
        ]);
        let rl_idx = rev_list_exec
            .iter()
            .position(|a| a == "rev-list")
            .expect("rev-list");
        assert_eq!(rev_list_exec[rl_idx + 1], "--no-ext-diff");
        assert_eq!(rev_list_exec[rl_idx + 2], "--no-textconv");

        let cat_file_exec = harden_git_exec_args(&[
            "cat-file".to_string(),
            "-p".to_string(),
            "HEAD:Cargo.toml".to_string(),
        ]);
        assert!(!cat_file_exec.iter().any(|a| a == "--no-textconv"));
        assert!(!cat_file_exec.iter().any(|a| a == "--no-ext-diff"));

        // Guard flags must still be injected when matching tokens appear after `--` or as operands.
        for (input, sub, expected_after) in [
            (
                vec!["diff", "HEAD", "--", "--no-ext-diff"],
                "diff",
                vec!["--no-ext-diff", "--no-textconv"],
            ),
            (
                vec!["diff", "-S", "--no-ext-diff", "HEAD"],
                "diff",
                vec!["--no-ext-diff", "--no-textconv"],
            ),
            (
                vec!["rev-list", "-p", "HEAD", "--", "--no-ext-diff"],
                "rev-list",
                vec!["--no-ext-diff", "--no-textconv"],
            ),
            (
                vec!["grep", "-e", "--no-textconv", "src/"],
                "grep",
                vec!["--no-textconv"],
            ),
        ] {
            let owned: Vec<String> = input.into_iter().map(str::to_string).collect();
            let hardened = harden_git_exec_args(&owned);
            let idx = hardened.iter().position(|a| a == sub).expect(sub);
            for (offset, exp) in expected_after.iter().enumerate() {
                assert_eq!(
                    hardened.get(idx + 1 + offset).map(String::as_str),
                    Some(*exp),
                    "input={owned:?} hardened={hardened:?}"
                );
            }
        }
        let stash_smuggled = harden_git_exec_args(&[
            "stash".to_string(),
            "show".to_string(),
            "--".to_string(),
            "--no-ext-diff".to_string(),
        ]);
        let sh_idx = stash_smuggled
            .iter()
            .position(|a| a == "show")
            .expect("stash show");
        assert_eq!(stash_smuggled[sh_idx + 1], "--no-ext-diff");
        assert_eq!(stash_smuggled[sh_idx + 2], "--no-textconv");
    }

    #[test]
    fn branch_and_tag_block_abbreviations_and_list_combinations_while_allowing_readonly() {
        for rejected in [
            "branch --list -D main",
            "branch --list --unset-up",
            "branch --merged -D main",
            "branch --no-merged --delete",
            "branch --",
            "branch -- main",
            "branch -a main",
            "branch -v main",
            "branch --unset-up",
            "branch --set-upstream-t origin/main",
            "branch --set-upstream-t=origin/main",
            "branch --edit-descr",
            "branch --del main",
            "branch --mov old new",
            "branch --cop old new",
            "branch --for",
            "branch --for=evil",
            "branch --cre main",
            "branch --tra main",
            "branch --no-tra main",
            "branch --delete-merged main",
            "branch --dry-run",
            "branch --list=main",
            "tag -l -d v1.0",
            "tag -l --delete v1.0",
            "tag --ann v1.0",
            "tag --sig v1.0",
            "tag --mes evil v1.0",
            "tag --fil secret.txt v1.0",
            "tag --cle strip v1.0",
            "tag --cre v1.0",
            "tag --trai key=val v1.0",
            "tag --for v1.0",
        ] {
            assert!(
                validate_readonly_git_args(rejected).is_err(),
                "expected mutating/abbreviated branch or tag query to be rejected: {rejected}"
            );
        }

        for allowed in [
            "branch --list",
            "branch --list -- main",
            "branch --all",
            "branch --remotes",
            "branch --show-current",
            "branch --merged",
            "branch --merged main",
            "branch --merged=main",
            "branch --no-merged",
            "branch --no-merged=main",
            "branch --contains HEAD",
            "branch --contains=HEAD",
            "branch --no-contains HEAD",
            "branch --no-contains=HEAD",
            "branch --points-at HEAD",
            "branch --points-at=HEAD",
            "branch --format=%(refname)",
            "branch --format %(refname)",
            "branch --sort=-committerdate",
            "branch --sort -committerdate",
            "branch --abbrev",
            "branch --abbrev=8",
            "branch --no-abbrev",
            "branch --color",
            "branch --color=always",
            "branch --no-color",
            "branch --column",
            "branch --column=dense",
            "branch --no-column",
            "branch --verbose",
            "branch --quiet",
            "branch --ignore-case",
            "tag --verify v1.0",
            "tag -v v1.0",
            "tag --list",
            "tag --merged=main",
            "tag --no-merged=main",
            "tag --contains=HEAD",
            "tag --no-contains=HEAD",
            "tag --points-at=HEAD",
            "tag --format=%(refname)",
            "tag --sort=-creatordate",
            "tag --color=never",
            "tag --no-color",
            "tag --column=plain",
            "tag --no-column",
            "tag --ignore-case",
            "tag -ln 5",
        ] {
            assert!(
                validate_readonly_git_args(allowed).is_ok(),
                "expected read-only branch or tag query to be allowed: {allowed}"
            );
        }
    }

    #[test]
    fn grep_regexp_shortlog_author_eq_and_tokenize_quotes_escapes() {
        assert_eq!(
            validate_readonly_git_args("grep --regexp -e").expect("grep --regexp -e"),
            vec!["grep", "--regexp", "-e"]
        );
        assert!(validate_readonly_git_args("grep --regexp").is_err());
        assert!(validate_readonly_git_args("grep --regexp=foo --ext-diff").is_err());

        let sl_validated =
            validate_readonly_git_args("shortlog --author=alice").expect("shortlog --author=alice");
        assert_eq!(sl_validated, vec!["shortlog", "--author=alice"]);
        let sl_exec = harden_git_exec_args(&sl_validated);
        assert_eq!(sl_exec.last().map(String::as_str), Some("HEAD"));

        let sl_dashdash = harden_git_exec_args(&[
            "shortlog".to_string(),
            "--author=alice".to_string(),
            "--".to_string(),
            "src/".to_string(),
        ]);
        let dd_idx = sl_dashdash.iter().position(|a| a == "--").expect("--");
        assert_eq!(
            sl_dashdash.get(dd_idx - 1).map(String::as_str),
            Some("HEAD")
        );

        let sl_spaced = harden_git_exec_args(&[
            "shortlog".to_string(),
            "--author".to_string(),
            "alice".to_string(),
        ]);
        assert_eq!(sl_spaced.last().map(String::as_str), Some("HEAD"));

        assert_eq!(
            tokenize_args(r#"log --format="%H %s""#).expect("double-quoted arg"),
            vec!["log", "--format=%H %s"]
        );
        assert_eq!(
            tokenize_args(r#""foo \"bar\" baz\\""#).expect("escaped quotes and backslash"),
            vec![r#"foo "bar" baz\"#]
        );
        assert_eq!(
            tokenize_args(r#""C:\dir\file""#).expect("non-special backslash in double quotes"),
            vec![r"C:\dir\file"]
        );
        assert_eq!(
            tokenize_args(r#"'say "hi"'"#).expect("double quotes inside single quotes"),
            vec![r#"say "hi""#]
        );
        assert_eq!(
            tokenize_args(r"diff -- src\main.rs").expect("unquoted windows backslash path"),
            vec!["diff", "--", r"src\main.rs"]
        );
        assert!(tokenize_args(r#""unterminated \""#).is_err());
        assert!(tokenize_args("'unterminated").is_err());
    }

    const BRANCH_DANGEROUS_LONG_FLAGS: &[&str] = &[
        "delete",
        "no-delete",
        "delete-merged",
        "no-delete-merged",
        "dry-run",
        "no-dry-run",
        "move",
        "no-move",
        "copy",
        "no-copy",
        "force",
        "no-force",
        "create-reflog",
        "no-create-reflog",
        "set-upstream-to",
        "no-set-upstream-to",
        "unset-upstream",
        "no-unset-upstream",
        "edit-description",
        "no-edit-description",
        "track",
        "no-track",
        "recurse-submodules",
        "no-recurse-submodules",
    ];

    const TAG_DANGEROUS_LONG_FLAGS: &[&str] = &[
        "delete",
        "annotate",
        "no-annotate",
        "sign",
        "no-sign",
        "local-user",
        "no-local-user",
        "force",
        "no-force",
        "message",
        "file",
        "no-file",
        "edit",
        "no-edit",
        "cleanup",
        "no-cleanup",
        "create-reflog",
        "no-create-reflog",
        "trailer",
        "no-trailer",
    ];

    fn git_prop_cfg() -> ProptestConfig {
        ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum QuoteStyle {
        Unquoted,
        Single,
        Double,
    }

    fn quote_style_strategy() -> impl Strategy<Value = QuoteStyle> {
        prop_oneof![
            Just(QuoteStyle::Unquoted),
            Just(QuoteStyle::Single),
            Just(QuoteStyle::Double),
        ]
    }

    fn serialize_token_for_git_args(tok: &str, style: QuoteStyle) -> String {
        let effective = match style {
            QuoteStyle::Unquoted
                if !tok
                    .chars()
                    .any(|c| c.is_whitespace() || c == '\'' || c == '"') =>
            {
                QuoteStyle::Unquoted
            }
            QuoteStyle::Single if !tok.contains('\'') => QuoteStyle::Single,
            _ => QuoteStyle::Double,
        };
        match effective {
            QuoteStyle::Unquoted => tok.to_string(),
            QuoteStyle::Single => format!("'{tok}'"),
            QuoteStyle::Double => {
                let mut out = String::with_capacity(tok.len() + 2);
                out.push('"');
                for ch in tok.chars() {
                    if ch == '\\' || ch == '"' {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push('"');
                out
            }
        }
    }

    fn token_fragment_strategy() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                Just("a"),
                Just("b"),
                Just("-"),
                Just(r"\"),
                Just("\""),
                Just("'"),
                Just(" "),
                Just("\t"),
                Just("中文"),
                Just("🚀"),
            ],
            1..8,
        )
        .prop_map(|v| v.concat())
    }

    proptest! {
        #![proptest_config(git_prop_cfg())]

        #[test]
        fn prop_tokenize_args_never_panics_on_quotes_escapes_and_whitespace(
            token_specs in prop::collection::vec(
                (
                    token_fragment_strategy(),
                    quote_style_strategy(),
                    prop::sample::select(&[" ", "  ", "\t", "\n"][..]),
                ),
                0..10,
            ),
            leading_ws in prop::sample::select(&["", " ", "\t"][..]),
            trailing_ws in prop::sample::select(&["", " ", "\n"][..]),
            noisy_bytes in proptest::collection::vec(any::<u8>(), 0..96),
            noisy_chars in proptest::collection::vec(
                prop_oneof![
                    Just('"'),
                    Just('\''),
                    Just('\\'),
                    Just(' '),
                    Just('\t'),
                    Just('\n'),
                    Just('a'),
                    Just('-'),
                    Just('中'),
                ],
                0..48,
            ),
        ) {
            // (1) Exact roundtrip from serialized unquoted/single-quoted/double-quoted/backslash tokens.
            let mut cmdline = String::from(leading_ws);
            let mut expected = Vec::with_capacity(token_specs.len());
            for (idx, (tok, style, sep)) in token_specs.iter().enumerate() {
                if idx > 0 {
                    cmdline.push_str(sep);
                }
                cmdline.push_str(&serialize_token_for_git_args(tok, *style));
                expected.push(tok.clone());
            }
            cmdline.push_str(trailing_ws);
            prop_assert_eq!(tokenize_args(&cmdline), Ok(expected));

            // (2) Arbitrary messy lossy bytes & mixed quote/escape streams never panic.
            let lossy_noisy = String::from_utf8_lossy(&noisy_bytes);
            if let Ok(toks) = tokenize_args(&lossy_noisy) {
                prop_assert!(toks.iter().all(|t| !t.is_empty()));
            }
            let char_noisy: String = noisy_chars.into_iter().collect();
            if let Ok(toks) = tokenize_args(&char_noisy) {
                prop_assert!(toks.iter().all(|t| !t.is_empty()));
            }
        }

        #[test]
        fn prop_tokenize_args_rejects_odd_unclosed_unescaped_quotes_with_escapes(
            balanced_pairs in 0usize..4,
            use_double_quote in any::<bool>(),
            pieces in proptest::collection::vec(
                prop_oneof![
                    Just("a"),
                    Just(" "),
                    Just(r#"\""#),
                    Just(r"\\"),
                    Just(r"\x"),
                ],
                0..16,
            ),
            trailing_backslash in any::<bool>(),
        ) {
            let mut input = String::new();
            if use_double_quote {
                for _ in 0..balanced_pairs {
                    input.push_str(r#""tok \"q\" \\" "#);
                }
                input.push('"');
                for p in pieces {
                    input.push_str(p);
                }
                if trailing_backslash {
                    input.push('\\');
                }
            } else {
                for _ in 0..balanced_pairs {
                    input.push_str("'tok' ");
                }
                input.push('\'');
                for p in pieces {
                    input.push_str(p);
                }
                if trailing_backslash {
                    input.push('\\');
                }
            }
            prop_assert!(
                tokenize_args(&input).is_err(),
                "expected unterminated quote to fail: {input:?}"
            );
        }
    }

    #[test]
    fn branch_and_tag_reject_all_dangerous_long_option_prefixes() {
        for (subcmd, flags) in [
            ("branch", BRANCH_DANGEROUS_LONG_FLAGS),
            ("tag", TAG_DANGEROUS_LONG_FLAGS),
        ] {
            for flag in flags {
                for prefix_len in 1..=flag.len() {
                    let prefix = &flag[..prefix_len];
                    for with_eq_val in [false, true] {
                        let opt = if with_eq_val {
                            format!("--{prefix}=val")
                        } else {
                            format!("--{prefix}")
                        };
                        for with_list in [false, true] {
                            let query = if with_list {
                                format!("{subcmd} --list {opt} target")
                            } else {
                                format!("{subcmd} {opt} target")
                            };
                            assert!(
                                validate_readonly_git_args(&query).is_err(),
                                "expected dangerous prefix query to be rejected: {query}"
                            );
                        }
                    }
                }
            }
        }
    }
}

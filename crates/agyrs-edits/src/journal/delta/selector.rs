fn command_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for character in command.chars() {
        match quote {
            Some(delimiter) if character == delimiter => quote = None,
            Some(_) => word.push(character),
            None if matches!(character, '\'' | '"') => quote = Some(character),
            None if character.is_whitespace() || character == ';' => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            None => word.push(character),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    // A compound command can contain arguments belonging to a later invocation.
    if !command.contains([';', '|', '&', '\n', '\r']) {
        join_pwsh_command(&mut words);
    }
    words
}

fn executable_is(word: &str, expected: &str) -> bool {
    let executable = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let extension_start = executable.len().saturating_sub(4);
    let stem = executable
        .get(..extension_start)
        .filter(|_| {
            executable
                .get(extension_start..)
                .is_some_and(|extension| extension.eq_ignore_ascii_case(".exe"))
        })
        .unwrap_or(executable);
    stem.eq_ignore_ascii_case(expected)
}

fn option_value_is(word: &str, long: &str, short: &[&str]) -> bool {
    word == long
        || word.starts_with(&format!("{long}="))
        || short.iter().any(|option| {
            word == *option || (word.starts_with(option) && word.len() > option.len())
        })
}

fn cargo_option_takes_value(arg: &str) -> bool {
    [
        ("--package", &["-p"][..]),
        ("--exclude", &[][..]),
        ("--features", &["-F"][..]),
        ("--target", &[][..]),
        ("--manifest-path", &[][..]),
        ("--message-format", &[][..]),
        ("--jobs", &["-j"][..]),
        ("-Z", &[][..]),
        ("--profile", &[][..]),
        ("--target-dir", &[][..]),
        ("--out-dir", &[][..]),
        ("--config", &[][..]),
        ("--color", &[][..]),
        ("--test", &[][..]),
        ("--bin", &[][..]),
        ("--example", &[][..]),
        ("--bench", &[][..]),
    ]
    .iter()
    .any(|(long, short)| option_value_is(arg, long, short))
}

fn option_has_inline_value(arg: &str) -> bool {
    arg.contains('=')
        || ["-p", "-F", "-j", "-Z"]
            .iter()
            .any(|short| arg.starts_with(short) && arg.len() > short.len())
}

fn cargo_test_index(args: &[String], mut cursor: usize) -> Option<(usize, bool)> {
    if args.get(cursor).is_some_and(|arg| arg.starts_with('+')) {
        cursor += 1;
    }
    while let Some(arg) = args.get(cursor) {
        match arg.as_str() {
            "test" => return Some((cursor, false)),
            "nextest" if args.get(cursor + 1).is_some_and(|arg| arg == "run") => {
                return Some((cursor + 1, true));
            }
            _ => {}
        }
        if arg == "-C" || cargo_option_takes_value(arg) {
            cursor += if option_has_inline_value(arg) { 1 } else { 2 };
        } else if arg.starts_with('-') {
            cursor += 1;
        } else {
            return None;
        }
    }
    None
}

// Filter detection tolerates unfamiliar flags. Inferring a package from
// the command requires a known global prefix, without package selectors.
fn cargo_global_option(arg: &str) -> bool {
    matches!(
        arg,
        "--locked" | "--offline" | "--frozen" | "--quiet" | "-q" | "--verbose"
    ) || arg
        .strip_prefix("-v")
        .is_some_and(|tail| tail.bytes().all(|b| b == b'v'))
        || option_value_is(arg, "--color", &[])
        || option_value_is(arg, "--config", &[])
        || arg.starts_with("-C")
        || arg.starts_with("-Z")
}

/// Libtest success rows omit the package. Only a direct, single-package
/// invocation can supply that part of the identity for an unqualified row.
pub(super) fn single_cargo_package(command: &str, native: Option<&[String]>) -> Option<String> {
    let words;
    let (program, args) = if let Some(args) = native {
        (command, args)
    } else {
        // Do not infer a package from shell syntax that can expand into more
        // arguments (for example, Bash --{package=other,release}).
        if !command
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || " \t_./\\:=-+,'\"".contains(ch))
        {
            return None;
        }
        words = command_words(command);
        let (program, args) = words.split_first()?;
        // Bash can turn --pack\age=other into a second selector. Keep
        // backslashes in executable paths, filenames and option values.
        if args.iter().any(|arg| {
            let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
            flag.trim_start_matches('\\').starts_with('-') && flag.contains('\\')
        }) {
            return None;
        }
        (program.as_str(), args)
    };
    if !executable_is(program, "cargo") {
        return None;
    }
    let (test_index, false) = cargo_test_index(args, 0)? else {
        return None;
    };
    if args[..test_index]
        .iter()
        .any(|arg| arg.starts_with('-') && !cargo_global_option(arg))
    {
        return None;
    }
    let mut package = None;
    let mut args = args[test_index + 1..].iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let name = match arg {
            "--" => break,
            "--workspace" | "--all" | "--exclude" => return None,
            _ if arg.starts_with("--exclude=") => return None,
            "-p" | "--package" => args.next()?,
            _ => match arg
                .strip_prefix("--package=")
                .or_else(|| arg.strip_prefix("-p"))
            {
                Some(value) => value,
                // Cargo accepts bundled short flags such as -rpother.
                None if arg.starts_with('-') && !arg.starts_with("--") && arg.contains('p') => {
                    return None;
                }
                None => continue,
            },
        };
        if package.is_some()
            || name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        package = Some(name.to_owned());
    }
    package
}

fn libtest_args_are_filtered(args: &[String]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if matches!(
            arg.as_str(),
            "--skip" | "--ignored" | "--exclude-should-panic"
        ) || arg.starts_with("--skip=")
        {
            return true;
        }
        if matches!(
            arg.as_str(),
            "--test-threads" | "--format" | "--color" | "--logfile"
        ) {
            index += 2;
            continue;
        }
        if arg.starts_with('-') {
            index += 1;
            continue;
        }
        return true;
    }
    false
}

fn cargo_test_args_before_separator_are_filtered(args: &[String], nextest: bool) -> bool {
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if nextest {
            let (name, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(name, value)| (name, Some(value)));
            // Only -v and -r can precede a value-taking short flag. In
            // -vPRelease the R belongs to the profile, unlike -vRlatest.
            let short = name
                .strip_prefix('-')
                .map(|s| s.trim_start_matches(['v', 'r']));
            if matches!(name, "--filterset" | "--filter-expr" | "--rerun")
                || short.is_some_and(|s| s.starts_with(['E', 'R']))
            {
                return true;
            }
            if nextest_option_takes_value(name)
                || matches!(short, Some("P" | "j" | "p" | "F" | "Z"))
            {
                let Some(value) = inline.or_else(|| args.next()) else {
                    return true;
                };
                let filtered = match name {
                    "--partition" => partition_is_partial(Some(value)),
                    // Both "only" and the legacy "ignored-only" select a subset.
                    "--run-ignored" => !matches!(value, "default" | "all"),
                    "--platform-filter" => value != "any",
                    // A missing value must not consume a selector. Thread counts can be negative.
                    _ => {
                        value.is_empty()
                            || (inline.is_none()
                                && value.starts_with('-')
                                && value.parse::<i32>().is_err())
                    }
                };
                if filtered {
                    return true;
                }
                continue;
            }
        }
        if cargo_option_takes_value(arg) {
            if !option_has_inline_value(arg) {
                args.next();
            }
        } else if !arg.starts_with('-') {
            return true;
        }
    }
    false
}

fn nextest_option_takes_value(name: &str) -> bool {
    matches!(
        name,
        "--partition"
            | "--run-ignored"
            | "--platform-filter"
            | "--profile"
            | "--show-progress"
            | "--max-fail"
            | "--status-level"
            | "--final-status-level"
            | "--failure-output"
            | "--success-output"
            | "--no-tests"
            | "--test-threads"
            | "--retries"
            | "--store-dir"
            | "--cargo-profile"
            | "--build-jobs"
            | "--config-file"
            | "--archive-file"
            | "--archive-format"
            | "--workspace-remap"
    )
}

fn cargo_test_is_filtered(args: &[String], test_index: usize, nextest: bool) -> bool {
    let tail = &args[test_index + 1..];
    let Some(separator) = tail.iter().position(|arg| arg == "--") else {
        return cargo_test_args_before_separator_are_filtered(tail, nextest);
    };
    if cargo_test_args_before_separator_are_filtered(&tail[..separator], nextest) {
        return true;
    }
    libtest_args_are_filtered(&tail[separator + 1..])
}

fn partition_is_partial(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return true;
    };
    let value = value.rsplit_once(':').map_or(value, |(_, shard)| shard);
    let Some((index, total)) = value.split_once('/') else {
        return true;
    };
    let (Ok(index), Ok(total)) = (index.parse::<u32>(), total.parse::<u32>()) else {
        return true;
    };
    !(index == 1 && total == 1)
}

fn go_test_filter_option(arg: &str) -> bool {
    let option = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
    option.is_some_and(|option| {
        matches!(
            option.split('=').next().unwrap_or_default(),
            "run" | "skip" | "test.run" | "test.skip"
        )
    })
}

fn go_test_command_index(args: &[String], index: usize) -> Option<usize> {
    let mut cursor = index + 1;
    while let Some(arg) = args.get(cursor) {
        if arg == "test" {
            return Some(cursor);
        }
        if arg == "-C" {
            cursor += 2;
            continue;
        }
        if arg.starts_with("-C=") {
            cursor += 1;
            continue;
        }
        return None;
    }
    None
}

fn go_test_is_filtered(args: &[String], index: usize) -> bool {
    go_test_command_index(args, index).is_some_and(|test_index| {
        args[test_index + 1..]
            .iter()
            .any(|arg| go_test_filter_option(arg))
    })
}

fn env_assignment<'a>(args: &'a [String], index: usize, variable: &str) -> Option<&'a str> {
    let arg = args.get(index)?.trim_end_matches(';');
    let (name, value) = if let Some((name, value)) = arg.split_once('=') {
        (name, Some(value))
    } else {
        (arg, None)
    };
    let name = name.strip_suffix('+').unwrap_or(name);
    let name = match name.rsplit_once(':') {
        Some((scope, variable)) if scope.eq_ignore_ascii_case("$env") => variable,
        Some(_) => return None,
        None => name,
    };
    if !name.eq_ignore_ascii_case(variable) {
        return None;
    }
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        return Some(value);
    }

    let operator = args.get(index + 1)?.trim_end_matches(';');
    if matches!(operator, "=" | "+=") {
        return args.get(index + 2).map(String::as_str);
    }
    for prefix in ["+=", "="] {
        if let Some(value) = operator.strip_prefix(prefix) {
            return if value.is_empty() {
                args.get(index + 2).map(String::as_str)
            } else {
                Some(value)
            };
        }
    }
    Some(operator)
}

fn go_flags_select_tests(value: &str) -> bool {
    value
        .trim_end_matches(';')
        .split_whitespace()
        .any(|arg| go_test_filter_option(arg.trim_matches(['\'', '"'])))
}

fn inherited_go_filter() -> bool {
    std::env::var_os("GOFLAGS").is_some_and(|flags| go_flags_select_tests(&flags.to_string_lossy()))
}

fn go_flags_have_selector(args: &[String], inherited: bool) -> bool {
    if args
        .iter()
        .enumerate()
        .any(|(index, _)| env_assignment(args, index, "GOFLAGS").is_some_and(go_flags_select_tests))
    {
        return true;
    }
    // A literal assignment immediately before go replaces the inherited value.
    // Appends, interpolations and compound invocations remain conservative.
    if inherited
        && let [assignment, go, rest @ ..] = args
        && executable_is(go, "go")
        && let Some((name, value)) = assignment.split_once('=')
        && (name == "GOFLAGS" || name.eq_ignore_ascii_case("$env:GOFLAGS"))
        && !value.contains(['$', '%', '!', '`'])
        && !has_go_test_command(rest)
    {
        return false;
    }
    inherited
}

fn has_go_test_command(args: &[String]) -> bool {
    args.iter().enumerate().any(|(index, arg)| {
        executable_is(arg, "go") && go_test_command_index(args, index).is_some()
    })
}

fn pester_is_filtered(args: &[String], index: usize) -> bool {
    if !executable_is(&args[index], "Invoke-Pester") {
        return false;
    }
    args[index + 1..].iter().any(|arg| {
        let lower = arg.to_ascii_lowercase();
        let parameter = lower
            .split([':', '='])
            .next()
            .unwrap_or_default()
            .strip_prefix('-')
            .unwrap_or_default();
        [
            ("testname", 4),
            ("fullnamefilter", 4),
            ("tag", 2),
            ("tagfilter", 3),
            ("excludetag", 8),
            ("excludetagfilter", 8),
            ("path", 3),
            ("excludepath", 8),
        ]
        .iter()
        .any(|(name, minimum)| name.starts_with(parameter) && parameter.len() >= *minimum)
    })
}

fn dotnet_test_is_filtered(args: &[String], index: usize) -> bool {
    executable_is(&args[index], "dotnet")
        && args.get(index + 1).is_some_and(|arg| arg == "test")
        && args[index + 2..]
            .iter()
            .any(|arg| arg == "--filter" || arg.starts_with("--filter="))
}

fn node_args_are_filtered(args: &[String]) -> bool {
    args.iter().enumerate().any(|(index, arg)| {
        if !arg.starts_with("--test") {
            return false;
        }
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        let normalized = name
            .contains('_')
            .then(|| name.replace('_', "-") + &arg[name.len()..]);
        let arg = normalized.as_deref().unwrap_or(arg);
        if arg == "--test-only"
            || arg.starts_with("--test-only=")
            || matches!(arg, "--test-name-pattern" | "--test-skip-pattern")
            || arg.starts_with("--test-name-pattern=")
            || arg.starts_with("--test-skip-pattern=")
        {
            return true;
        }
        if arg == "--test-shard" {
            return partition_is_partial(args.get(index + 1).map(String::as_str));
        }
        arg.strip_prefix("--test-shard=")
            .is_some_and(|value| partition_is_partial(Some(value)))
    })
}

// PowerShell -Command consumes the remaining argv as one script. Collapse
// it once so the wrapper traversal cannot also recurse on each fragment.
fn join_pwsh_command(words: &mut Vec<String>) {
    let Some(exe) = words.first() else { return };
    if !executable_is(exe, "pwsh") && !executable_is(exe, "powershell") {
        return;
    }
    for index in 1..words.len().saturating_sub(2) {
        let Some(option) = words[index].strip_prefix(['-', '/']) else {
            continue;
        };
        match option.to_ascii_lowercase().as_str() {
            "c" | "command" => {
                let script = words[index + 1..].join(" ");
                words.truncate(index + 1);
                words.push(script);
                return;
            }
            "cwa" | "commandwithargs" | "f" | "file" => return,
            _ => {}
        }
    }
}

fn wrapped_shell_script(args: &[String], index: usize) -> Option<&str> {
    let executable = args.get(index)?;
    if ["bash", "sh", "dash", "zsh", "ksh", "fish"]
        .iter()
        .any(|shell| executable_is(executable, shell))
    {
        let fish = executable_is(executable, "fish");
        for option_index in index + 1..args.len() {
            let option = &args[option_index];
            if option == "--" {
                break;
            }
            let runs_command = option == "-c"
                || (!option.starts_with("--")
                    && option.starts_with('-')
                    && option[1..].contains('c'))
                || (fish && option == "--command");
            if runs_command && let Some(script) = args.get(option_index + 1) {
                return Some(script);
            }
            if fish && let Some(script) = option.strip_prefix("--command=") {
                return Some(script);
            }
        }
        return None;
    }
    if executable_is(executable, "pwsh") || executable_is(executable, "powershell") {
        for option_index in index + 1..args.len() {
            let option = &args[option_index];
            let lower = option.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "-c" | "/c"
                    | "-command"
                    | "/command"
                    | "-cwa"
                    | "/cwa"
                    | "-commandwithargs"
                    | "/commandwithargs"
            ) {
                return args.get(option_index + 1).map(String::as_str);
            }
            for prefix in ["-command:", "/command:", "-command=", "/command="] {
                if let Some(script) = lower.strip_prefix(prefix) {
                    let offset = option.len() - script.len();
                    return option.get(offset..);
                }
            }
        }
        return None;
    }
    if executable_is(executable, "cmd") {
        for option_index in index + 1..args.len() {
            let option = args[option_index].to_ascii_lowercase();
            if matches!(option.as_str(), "/c" | "/k") {
                return args.get(option_index + 1).map(String::as_str);
            }
        }
    }
    None
}

fn args_have_partial_test_selector(
    args: &[String],
    wrapper_depth: u8,
    inherited_go_filter: bool,
) -> bool {
    let inherited_go_filter = go_flags_have_selector(args, inherited_go_filter);
    if (inherited_go_filter && has_go_test_command(args)) || node_args_are_filtered(args) {
        return true;
    }
    for (index, arg) in args.iter().enumerate() {
        if executable_is(arg, "go") && go_test_is_filtered(args, index) {
            return true;
        }
        if pester_is_filtered(args, index) || dotnet_test_is_filtered(args, index) {
            return true;
        }
        if executable_is(arg, "cargo")
            && let Some((test_index, nextest)) = cargo_test_index(args, index + 1)
            && cargo_test_is_filtered(args, test_index, nextest)
        {
            return true;
        }
        if let Some(script) = wrapped_shell_script(args, index)
            && (wrapper_depth >= 8
                || args_have_partial_test_selector(
                    &command_words(script),
                    wrapper_depth + 1,
                    inherited_go_filter,
                ))
        {
            return true;
        }
    }
    false
}

pub(super) fn has_partial_test_selector(command: &str) -> bool {
    args_have_partial_test_selector(&command_words(command), 0, inherited_go_filter())
}

fn native_words(program: &str, args: &[String]) -> Vec<String> {
    let mut words = Vec::with_capacity(1 + args.len());
    words.push(program.to_owned());
    words.extend_from_slice(args);
    join_pwsh_command(&mut words);
    words
}

pub(super) fn native_has_partial_test_selector(program: &str, args: &[String]) -> bool {
    args_have_partial_test_selector(&native_words(program, args), 0, inherited_go_filter())
}

fn uncaptured_in(args: &[String], depth: u8) -> bool {
    args.iter().enumerate().any(|(index, word)| {
        matches!(word.as_str(), "--nocapture" | "--no-capture")
            || env_assignment(args, index, "RUST_TEST_NOCAPTURE")
                .is_some_and(|value| !matches!(value.trim_end_matches(';'), "" | "0"))
            || wrapped_shell_script(args, index).is_some_and(|script| {
                depth >= 8 || uncaptured_in(&command_words(script), depth + 1)
            })
    })
}

/// Uncaptured libtest output can splice arbitrary text into a real result line.
pub(super) fn uncaptured_libtest(command: &str, native: Option<&[String]>) -> bool {
    std::env::var_os("RUST_TEST_NOCAPTURE").is_some_and(|v| !v.is_empty() && v != "0")
        || match native {
            Some(args) => uncaptured_in(&native_words(command, args), 0),
            None => uncaptured_in(&command_words(command), 0),
        }
}

#[test]
fn native_cargo_package_requires_a_direct_unambiguous_test_command() {
    let select = |args: &[&str]| {
        let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        single_cargo_package("C:/Program Files/Cargo/cargo.EXE", Some(&args))
    };
    assert_eq!(
        select(&[
            "+stable",
            "--frozen",
            "--config",
            "test",
            "--color=never",
            "test",
            "-pdemo"
        ]),
        Some("demo".into()),
    );
    for args in [
        &["--locked", "nextest", "run", "-p", "demo"][..],
        &["--workspace", "test", "-p", "demo"],
        &["-p", "other", "test", "-p", "demo"],
        &["--", "test", "-p", "demo"],
        &["--locked", "test", "--all", "-p", "demo"],
        &["--locked", "test", "--exclude=other", "-p", "demo"],
        &["--locked", "test", "-p", "demo", "-rpother"],
        &["+stable", "test", "--", "-p", "demo"],
        &["--offline", "test", "--package=demo --package=other"],
    ] {
        assert_eq!(select(args), None, "{args:?}");
    }
}

#[test]
fn nextest_option_values_do_not_mask_or_create_selectors() {
    for (tail, filtered) in [
        ("--show-progress none", false),
        ("--show-progress bar -P default", false),
        ("--show-progress counter --max-fail 2", false),
        ("--show-progress=none -Pdefault --max-fail=5:wait", false),
        ("--run-ignored all --profile default --max-fail all", false),
        ("--run-ignored only", true),
        ("--run-ignored=only", true),
        ("--show-progress none -Etest(smoke)", true),
        ("--show-progress=none smoke", true),
        ("-Pdefault smoke", true),
        ("-P default --filterset=test(smoke)", true),
        ("--max-fail 2 --partition=count:1/2", true),
        ("--max-fail=2 -- --skip smoke", true),
        ("--show-progress -Etest(smoke)", true),
        ("--run-ignored --filterset=test(smoke)", true),
        ("--rerun=latest", true),
        ("-Rlatest", true),
        ("-vEtest(smoke)", true),
        ("-vRlatest", true),
        ("-rvP default --test-threads -1", false),
        ("-vPRelease", false),
        ("--platform-filter=host", true),
        ("--platform-filter any", false),
    ] {
        let args = format!("nextest run {tail}");
        assert_eq!(
            has_partial_test_selector(&format!("cargo {args}")),
            filtered,
            "{tail}"
        );
        let args: Vec<_> = args.split_whitespace().map(str::to_owned).collect();
        assert_eq!(
            native_has_partial_test_selector("cargo.exe", &args),
            filtered,
            "{tail}"
        );
    }
}

#[test]
fn node_test_option_aliases_only_normalize_the_option_name() {
    for option in [
        "--test_name_pattern=smoke_test",
        "--test-skip_pattern=ignore_this",
        "--test_shard=1/2",
        "--test_only",
        "--test-only=true",
        "--test-only=false",
    ] {
        assert!(
            native_has_partial_test_selector("node.exe", &[option.into()]),
            "{option}"
        );
    }
    for option in [
        "--test_shard=1/1",
        "--test_only_extra",
        "--title=--test_only",
    ] {
        assert!(
            !native_has_partial_test_selector("node.exe", &[option.into()]),
            "{option}"
        );
    }
}

#[test]
fn pwsh_command_joins_script_fragments_but_not_other_commands_or_script_args() {
    assert!(has_partial_test_selector(
        "pwsh -NoProfile -Command 'go test' -run Smoke"
    ));
    assert!(native_has_partial_test_selector(
        "pwsh.exe",
        &["-NoProfile", "-Command", "go test", "-run", "Smoke"].map(str::to_owned)
    ));
    for command in [
        "pwsh -CommandWithArgs 'go test' -run Smoke",
        "bash -c 'go test' -run Smoke",
        "pwsh -Command 'go test'; Write-Output -run Smoke",
    ] {
        assert!(!has_partial_test_selector(command), "{command}");
    }
}

#[test]
fn native_selectors_keep_literal_values_and_parse_wrapped_scripts() {
    let filtered = |program, args: &[&str]| {
        let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        native_has_partial_test_selector(program, &args)
    };
    assert!(filtered(
        "C:/Program Files/Cargo/cargo.exe",
        &["test", "smoke"]
    ));
    assert!(filtered(
        "bash.exe",
        &["-lc", "go test -run TestSmoke ./..."]
    ));
    assert!(filtered(
        "pwsh.exe",
        &["-Command", "Invoke-Pester -Tag Unit"]
    ));
    assert!(filtered("cmd.exe", &["/c", "node --test --test-only"]));
    assert!(!filtered(
        "cargo",
        &["test", "--manifest-path", "my project/Cargo.toml"]
    ));
    assert!(!filtered("node", &["--test", "test --test-only file.mjs"]));
}

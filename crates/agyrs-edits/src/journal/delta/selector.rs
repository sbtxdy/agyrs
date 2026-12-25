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

fn cargo_test_index(args: &[String], index: usize) -> Option<(usize, bool)> {
    let mut cursor = index + 1;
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
        if cargo_option_takes_value(arg) {
            cursor += if option_has_inline_value(arg) { 1 } else { 2 };
        } else if arg.starts_with('-') {
            cursor += 1;
        } else {
            return None;
        }
    }
    None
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
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if nextest && arg == "--partition" {
            let Some(value) = args.get(index + 1).map(String::as_str) else {
                return true;
            };
            if partition_is_partial(Some(value)) {
                return true;
            }
            index += 2;
            continue;
        }
        if nextest && let Some(value) = arg.strip_prefix("--partition=") {
            if partition_is_partial(Some(value)) {
                return true;
            }
            index += 1;
            continue;
        }
        if nextest && arg == "--run-ignored" {
            let Some(value) = args.get(index + 1).map(String::as_str) else {
                return true;
            };
            if value == "ignored-only" {
                return true;
            }
            index += 2;
            continue;
        }
        if nextest && let Some(value) = arg.strip_prefix("--run-ignored=") {
            if value == "ignored-only" {
                return true;
            }
            index += 1;
            continue;
        }
        if nextest
            && (arg == "-E"
                || (arg.starts_with("-E") && arg.len() > 2)
                || arg == "--filter-expr"
                || arg.starts_with("--filter-expr="))
        {
            return true;
        }
        if arg == "--" {
            return libtest_args_are_filtered(&args[index + 1..]);
        }
        if cargo_option_takes_value(arg) {
            index += if option_has_inline_value(arg) { 1 } else { 2 };
            continue;
        }
        if nextest && nextest_option_takes_value(arg) {
            index += if option_has_inline_value(arg) { 1 } else { 2 };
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

fn nextest_option_takes_value(arg: &str) -> bool {
    [
        "--status-level",
        "--final-status-level",
        "--failure-output",
        "--success-output",
        "--no-tests",
        "--test-threads",
        "--retries",
        "--store-dir",
        "--target-dir",
        "--cargo-profile",
        "--build-jobs",
        "--run-ignored",
        "--config-file",
        "--archive-file",
        "--archive-format",
        "--workspace-remap",
        "--message-format",
        "--color",
    ]
    .iter()
    .any(|option| option_value_is(arg, option, &[]))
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

fn go_flags_value(args: &[String], index: usize) -> Option<&str> {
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
    if !name.eq_ignore_ascii_case("GOFLAGS") {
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

fn go_flags_have_selector(args: &[String]) -> bool {
    args.iter().enumerate().any(|(index, _)| {
        go_flags_value(args, index).is_some_and(|value| {
            value
                .trim_end_matches(';')
                .split_whitespace()
                .any(go_test_filter_option)
        })
    })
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
    let inherited_go_filter = inherited_go_filter || go_flags_have_selector(args);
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
            && let Some((test_index, nextest)) = cargo_test_index(args, index)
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
    args_have_partial_test_selector(&command_words(command), 0, false)
}

pub(super) fn native_has_partial_test_selector(program: &str, args: &[String]) -> bool {
    let mut words = Vec::with_capacity(1 + args.len());
    words.push(program.to_owned());
    words.extend_from_slice(args);
    join_pwsh_command(&mut words);
    args_have_partial_test_selector(&words, 0, false)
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

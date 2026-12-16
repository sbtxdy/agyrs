//! Target-path extraction and protected-directory matching for command policy checks.

use super::policy::SegToken;
use crate::shared::win_path::is_symlink_or_reparse_point;
use agyrs_core::paths::{
    canonicalize_best_effort, get_home_dir, normalize_lexical, rel_posix_under, resolve_path,
    to_windows_io_path,
};
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const PROTECTED_HOME_PATHS: &[&str] = &[
    ".gemini/config",
    ".ssh",
    ".gitconfig",
    ".codex",
    ".aws",
    ".npmrc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".config/gh",
    ".kube",
    ".docker/config.json",
    ".pypirc",
    ".netrc",
];

const CONTENT_FLAGS: &[&str] = &[
    "-value",
    "-inputobject",
    "-encoding",
    "-width",
    "-delimiter",
    "-stream",
    "-separator",
];
const SKIP_FLAGS: &[&str] = &[
    "-filter",
    "-include",
    "-exclude",
    "-erroraction",
    "-warningaction",
    "-credential",
    "-ea",
];
const COMMON_VALUE_FLAGS: &[&str] = &[
    "-errorvariable",
    "-warningvariable",
    "-informationaction",
    "-informationvariable",
    "-progressaction",
    "-outvariable",
    "-outbuffer",
    "-pipelinevariable",
    "-wa",
    "-ev",
    "-wv",
    "-ia",
    "-iv",
    "-proga",
    "-ov",
    "-ob",
    "-pv",
];
const SWITCHES: &[&str] = &[
    "-force",
    "-nonewline",
    "-asbytestream",
    "-passthru",
    "-whatif",
    "-confirm",
    "-verbose",
    "-debug",
    "-vb",
    "-db",
    "-wi",
    "-cf",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    PathAndValue,
    Content,
    Copy,
    AllPaths,
}

fn writer_kind(cmd: &str) -> Option<TargetKind> {
    Some(match cmd {
        "set-content" | "sc" | "add-content" | "ac" => TargetKind::PathAndValue,
        "out-file" | "clear-content" | "clc" | "new-item" | "ni" | "tee" | "tee-object" => {
            TargetKind::Content
        }
        "cp" | "copy-item" | "cpi" | "copy" => TargetKind::Copy,
        "mv" | "move-item" | "mi" | "move" | "ren" | "rename-item" | "rni" | "rm" | "del"
        | "erase" | "rmdir" | "rd" | "remove-item" | "ri" | "unlink" => TargetKind::AllPaths,
        _ => return None,
    })
}

pub(super) fn is_pwsh_writer(program: &str) -> bool {
    // Module-qualified cmdlets are valid, but an explicit cp.exe uses native argv.
    let name = program
        .rsplit('\\')
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    name != "unlink" && writer_kind(&name).is_some()
}

#[derive(PartialEq, Eq)]
enum Parameter {
    Path,
    Destination,
    Value,
    Switch,
    Unknown,
}

fn writer_parameter(cmd: &str, kind: TargetKind, name: &str, pwsh: bool) -> Parameter {
    let matches = |flags: &[&str]| {
        flags
            .iter()
            .any(|&flag| name == flag || (pwsh && name.len() > 1 && flag.starts_with(name)))
    };
    let file_output = matches!(cmd, "out-file" | "tee-object" | "tee");
    if matches(&["-path", "-literalpath", "-pspath", "-lp"])
        || name == "-filepath"
        || (file_output && matches(&["-filepath"]))
    {
        return Parameter::Path;
    }
    if matches!(name, "-destination" | "-newname" | "--target-directory")
        || (kind == TargetKind::Copy && name == "-t")
        || ((kind == TargetKind::Copy || matches!(cmd, "mv" | "move-item" | "mi" | "move"))
            && matches(&["-destination"]))
        || (matches!(cmd, "ren" | "rename-item" | "rni") && matches(&["-newname"]))
    {
        return Parameter::Destination;
    }
    // A short switch such as -f must never consume the following path as -Filter.
    if matches(SWITCHES) {
        return Parameter::Switch;
    }
    if matches(SKIP_FLAGS)
        || (pwsh && matches(COMMON_VALUE_FLAGS))
        || (matches!(kind, TargetKind::PathAndValue | TargetKind::Content)
            && matches(CONTENT_FLAGS))
        || (pwsh && matches!(cmd, "new-item" | "ni") && matches(&["-itemtype", "-type", "-target"]))
        || (pwsh && matches!(cmd, "tee" | "tee-object") && matches(&["-variable"]))
        || (pwsh && kind == TargetKind::Copy && matches(&["-fromsession", "-tosession"]))
    {
        return Parameter::Value;
    }
    Parameter::Unknown
}

fn check_dd_targets(
    args: &[SegToken],
    cwd: &Path,
    protected: &[ProtectedRoot],
) -> Result<(), String> {
    for target in args.iter().filter_map(|arg| arg.text.strip_prefix("of=")) {
        let normalized = target.replace('\\', "/").to_ascii_lowercase();
        if normalized.starts_with("//./")
            || (normalized.starts_with("/dev/") && normalized != "/dev/null")
        {
            return Err("dd targeting a device".into());
        }
        check_protected_target(target, cwd, protected, "dd")?;
    }
    Ok(())
}

// Return the option that consumes the rest of a short cluster (or its GNU
// long equivalent), together with whether its argument is attached.
fn sed_option(word: &str) -> Option<(char, bool)> {
    if word.starts_with("--") {
        let name = word.split_once('=').map_or(word, |(name, _)| name);
        if name.len() <= 2 || name == "--f" {
            // --f is ambiguous between --file and --follow-symlinks.
            return None;
        }
        let (_, option) = [
            ("--in-place", 'i'),
            ("--expression", 'e'),
            ("--file", 'f'),
            ("--line-length", 'l'),
        ]
        .into_iter()
        .find(|(long, _)| long.starts_with(name))?;
        return Some((option, name.len() != word.len()));
    }
    let mut flags = word.strip_prefix('-')?.chars();
    let option = flags.find(|&ch| matches!(ch, 'i' | 'e' | 'f' | 'l'))?;
    Some((option, !flags.as_str().is_empty()))
}

fn check_sed_targets(
    args: &[SegToken],
    cwd: &Path,
    protected: &[ProtectedRoot],
) -> Result<(), String> {
    let mut in_place = false;
    let mut explicit_script = false;
    let mut operands = Vec::new();
    let mut words = args.iter().map(|arg| arg.text.as_str());
    while let Some(word) = words.next() {
        if word == "--" {
            operands.extend(words);
            break;
        }
        if word == "-" || !word.starts_with('-') {
            operands.push(word);
            continue;
        }
        let Some((option, attached)) = sed_option(word) else {
            continue;
        };
        if option == 'i' {
            // GNU sed only accepts an attached optional backup suffix.
            in_place = true;
        } else {
            explicit_script |= matches!(option, 'e' | 'f');
            if !attached {
                words.next();
            }
        }
    }
    // GNU option permutation allows -e/-f after an input file. Only decide
    // whether the first operand is the script after seeing all the options.
    if in_place {
        for input in operands.into_iter().skip(usize::from(!explicit_script)) {
            check_protected_target(input, cwd, protected, "sed")?;
        }
    }
    Ok(())
}

pub(super) fn check_write_delete_targets(
    cmd: &str,
    args: &[SegToken],
    pwsh: bool,
    cwd: &Path,
    protected: &[ProtectedRoot],
) -> Result<(), String> {
    let kind = match cmd {
        "dd" => return check_dd_targets(args, cwd, protected),
        "sed" => return check_sed_targets(args, cwd, protected),
        _ => match writer_kind(cmd) {
            Some(kind) => kind,
            None => return Ok(()),
        },
    };
    let check_group = |values: &[SegToken]| {
        values
            .iter()
            .try_for_each(|value| check_protected_target(&value.text, cwd, protected, cmd))
    };
    let mut positional = Vec::new();
    let mut path_bound = false;
    let mut destination_bound = false;
    let mut bind_value = kind == TargetKind::PathAndValue;
    let mut groups = args.split_inclusive(|token| !token.comma_after);
    while let Some(group) = groups.next() {
        let first = &group[0];
        let word = first.text.as_str();
        if !word.starts_with('-') || (pwsh && first.quoted) {
            let cmd_switch = !pwsh
                && word.starts_with('/')
                && word.len() <= 3
                && word.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic)
                && !word[1..].contains(['/', '\\']);
            if !cmd_switch {
                positional.push(group);
            }
            continue;
        }
        if word == "--" {
            positional.extend(groups);
            break;
        }
        let (flag, inline) = word
            .split_once('=')
            .filter(|(key, _)| key.eq_ignore_ascii_case("--target-directory"))
            .or_else(|| word.split_once(':'))
            .map_or((word, None), |(key, value)| (key, Some(value)));
        let parameter = writer_parameter(cmd, kind, &flag.to_ascii_lowercase(), pwsh);
        match parameter {
            Parameter::Unknown => {
                // Unknown options can change positional binding. Check all candidates.
                bind_value = false;
                continue;
            }
            Parameter::Switch if inline.is_none() => continue,
            Parameter::Path => path_bound = true,
            Parameter::Destination => destination_bound = true,
            _ => {}
        }
        // Consume the entire argument even for a non-path -Value or a copy source.
        let inline = inline.filter(|value| !value.is_empty());
        let values = if inline.is_none() && group.len() == 1 {
            groups.next()
        } else {
            None
        };
        if parameter == Parameter::Destination
            || (parameter == Parameter::Path && kind != TargetKind::Copy)
        {
            if let Some(value) = inline {
                check_protected_target(value, cwd, protected, cmd)?;
            }
            check_group(&group[1..])?;
            if let Some(values) = values {
                check_group(values)?;
            }
        }
    }
    // Named parameters bind first. Positional Path and Value may each be arrays.
    if bind_value {
        positional.truncate(usize::from(!path_bound));
    }
    if kind == TargetKind::Copy {
        if !destination_bound
            && (path_bound || positional.len() >= 2)
            && let Some(destination) = positional.last()
        {
            check_group(destination)?;
        }
        return Ok(());
    }
    positional.into_iter().try_for_each(check_group)
}

// The lexical gate resolves targets against the launch cwd. If a command changes that
// directory, keep the default Codex protection instead of guessing where it will write.
static CHANGES_CWD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?im)(?:^|[;&|(){}'"])\s*(?:cd|chdir|pushd|popd|sl|(?:set|push|pop)-location)(?:\s|$)"#,
        r"|\bchdir\s*\(|(?:^|\s)--(?:cwd|chdir)(?:\s|=|$)|\benv\s+-C",
    ))
    .expect("valid directory change regex")
});

pub(super) struct ProtectedRoot {
    lexical: PathBuf,
    canonical: PathBuf,
    // Only the built-in Codex root can have a writable checkout. Explicit read-only roots win.
    checkout: Option<PathBuf>,
}

impl ProtectedRoot {
    fn new(path: &Path) -> Self {
        Self {
            lexical: normalize_lexical(path),
            canonical: canonicalize_best_effort(path),
            checkout: None,
        }
    }

    fn active_checkout(&self, cwd: &Path) -> Option<PathBuf> {
        let relative = rel_posix_under(&self.lexical.join("worktrees"), cwd)?;
        let mut parts = relative.split('/');
        let checkout = Path::new("worktrees")
            .join(parts.next()?)
            .join(parts.next()?);
        rel_posix_under(
            &self.canonical.join(&checkout),
            &canonicalize_best_effort(cwd),
        )?;
        Some(checkout)
    }

    fn protects(&self, lex: &Path, canon: &Path) -> bool {
        let Some(relative) = rel_posix_under(&self.lexical, lex) else {
            return rel_posix_under(&self.canonical, canon).is_some()
                || rel_posix_under(&self.lexical, canon).is_some();
        };
        let Some(checkout) = &self.checkout else {
            return true;
        };
        let inside = |root: &Path, path: &Path| {
            rel_posix_under(&root.join(checkout), path).is_some_and(|rel| !rel.is_empty())
        };
        if !inside(&self.lexical, lex) || !inside(&self.canonical, canon) {
            return true;
        }

        // Best-effort canonicalization can stop before a dangling link. Do not grant the
        // checkout exception through a reparse point or an ambiguous Windows path component.
        let mut path = self.lexical.clone();
        for part in relative.split('/') {
            if part.ends_with(['.', ' ']) || part.contains([':', '$', '%']) {
                return true;
            }
            path.push(part);
            match std::fs::symlink_metadata(to_windows_io_path(&path).as_ref()) {
                Ok(meta) if is_symlink_or_reparse_point(&meta) => return true,
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return true,
                _ => {}
            }
        }
        false
    }
}

pub(super) fn collect_protected_roots(
    cwd: &Path,
    read_only_dirs: &[PathBuf],
    command: &[impl AsRef<str>],
) -> Vec<ProtectedRoot> {
    let mut roots = Vec::new();
    let mut push_dir = |raw: &Path| {
        if !raw.as_os_str().is_empty() {
            let abs = resolve_path(&raw.to_string_lossy(), cwd);
            roots.push(ProtectedRoot::new(&abs));
        }
    };
    for dir in read_only_dirs {
        push_dir(dir);
    }
    if let Some(env_val) = std::env::var_os("AGYRS_READ_ONLY_DIRS") {
        for dir in std::env::split_paths(&env_val) {
            push_dir(&dir);
        }
    }
    if let Some(home) = get_home_dir() {
        for rel in PROTECTED_HOME_PATHS {
            let mut root = ProtectedRoot::new(&home.join(rel));
            if *rel == ".codex" {
                root.checkout = root.active_checkout(cwd).filter(|_| {
                    !command
                        .iter()
                        .any(|text| CHANGES_CWD.is_match(text.as_ref()))
                });
            }
            roots.push(root);
        }
    }
    roots
}

pub(super) fn check_protected_target(
    raw: &str,
    cwd: &Path,
    protected: &[ProtectedRoot],
    op: &str,
) -> Result<(), String> {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    if trimmed.is_empty() {
        return Ok(());
    }
    let norm_raw = trimmed.replace('\\', "/").to_ascii_lowercase();
    for pat in PROTECTED_HOME_PATHS {
        for prefix in [
            "~/",
            "%userprofile%/",
            "$home/",
            "${home}/",
            "$env:userprofile/",
        ] {
            let full = format!("{prefix}{pat}");
            let suffix = norm_raw
                .strip_prefix(&full)
                .and_then(|s| s.strip_prefix('/'));
            if *pat == ".codex"
                && let Some(path) = suffix
                && protected
                    .iter()
                    .filter_map(|root| root.checkout.as_ref())
                    .any(|checkout| rel_posix_under(checkout, Path::new(path)).is_some())
            {
                // Resolve the home alias below and apply all normal target checks.
                continue;
            }
            if norm_raw == full || suffix.is_some() {
                return Err(format!("{op} targeting protected path '{trimmed}'"));
            }
        }
    }
    let expanded = if let Some(home) = get_home_dir() {
        let low = trimmed.to_ascii_lowercase();
        ["%userprofile%", "$env:userprofile", "${home}", "$home", "~"]
            .into_iter()
            .find_map(|prefix| {
                if low == prefix {
                    Some(home.clone())
                } else {
                    low.strip_prefix(prefix)
                        .filter(|r| r.starts_with(['/', '\\']))
                        .map(|_| {
                            home.join(trimmed[prefix.len() + 1..].trim_start_matches(['/', '\\']))
                        })
                }
            })
            .unwrap_or_else(|| resolve_path(trimmed, cwd))
    } else {
        resolve_path(trimmed, cwd)
    };
    let (lex, canon) = (
        normalize_lexical(&expanded),
        canonicalize_best_effort(&expanded),
    );
    if [&lex, &canon]
        .iter()
        .any(|path| path.iter().any(|part| part.eq_ignore_ascii_case(".git")))
        || protected.iter().any(|root| root.protects(&lex, &canon))
    {
        return Err(format!("{op} targeting protected path '{trimmed}'"));
    }
    Ok(())
}

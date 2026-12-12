//! Target-path extraction and protected-directory matching for command policy checks.

use super::policy::SegToken;
use agyrs_core::paths::{
    canonicalize_best_effort, get_home_dir, normalize_lexical, rel_posix_under, resolve_path,
};
use std::path::{Path, PathBuf};

const PROTECTED_HOME_PATHS: &[&str] = &[
    ".gemini/config",
    ".ssh",
    ".gitconfig",
    ".codex",
    ".aws",
    ".npmrc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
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
const PATH_FLAGS: &[&str] = &[
    "-path",
    "-literalpath",
    "-filepath",
    "-destination",
    "-newname",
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

pub(super) fn check_write_delete_targets(
    cmd: &str,
    args: &[SegToken],
    cwd: &Path,
    protected: &[(PathBuf, PathBuf)],
) -> Result<(), String> {
    let kind = match cmd {
        "set-content" | "out-file" | "add-content" => 1,
        "cp" | "copy-item" | "cpi" | "copy" => 2,
        "mv" | "move-item" | "mi" | "move" | "ren" | "rename-item" | "rm" | "del" | "erase"
        | "rmdir" | "rd" | "remove-item" | "ri" | "unlink" => 3,
        _ => return Ok(()),
    };
    let (mut named, mut pos, mut i) = (Vec::new(), Vec::new(), 0usize);
    while i < args.len() {
        let low = args[i].text.to_ascii_lowercase();
        if let Some((_, val)) = args[i].text.split_once('=')
            && low.starts_with("--target-directory=")
        {
            named.push(val);
        } else if let Some((_, val)) = args[i].text.split_once(':')
            && ((kind == 2 && low.starts_with("-destination:"))
                || (kind != 2
                    && matches!(
                        low.split(':').next(),
                        Some("-path" | "-literalpath" | "-filepath" | "-destination" | "-newname")
                    )))
        {
            named.push(val);
        } else if (kind == 2
            && matches!(low.as_str(), "-destination" | "-t" | "--target-directory"))
            || (kind != 2 && PATH_FLAGS.contains(&low.as_str()))
        {
            if let Some(nxt) = args.get(i + 1) {
                named.push(nxt.text.as_str());
                i += 1;
            }
        } else if (kind == 1 && CONTENT_FLAGS.contains(&low.as_str()))
            || SKIP_FLAGS.contains(&low.as_str())
        {
            i += 1;
        } else if !low.starts_with('-')
            && !(low.starts_with('/')
                && low.len() <= 3
                && low.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic)
                && !low[1..].contains(['/', '\\']))
        {
            pos.push(args[i].text.as_str());
        }
        i += 1;
    }
    for t in named {
        check_protected_target(t, cwd, protected, cmd)?;
    }
    if kind == 2 {
        if pos.len() >= 2
            && let Some(dst) = pos.last()
        {
            check_protected_target(dst, cwd, protected, cmd)?;
        }
    } else {
        for t in pos {
            check_protected_target(t, cwd, protected, cmd)?;
        }
    }
    Ok(())
}

pub(super) fn collect_protected_roots(
    cwd: &Path,
    read_only_dirs: &[PathBuf],
) -> Vec<(PathBuf, PathBuf)> {
    let mut roots = Vec::new();
    let mut push_dir = |raw: &Path| {
        if !raw.as_os_str().is_empty() {
            let abs = resolve_path(&raw.to_string_lossy(), cwd);
            roots.push((normalize_lexical(&abs), canonicalize_best_effort(&abs)));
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
            let p = home.join(rel);
            roots.push((normalize_lexical(&p), canonicalize_best_effort(&p)));
        }
    }
    roots
}

pub(super) fn check_protected_target(
    raw: &str,
    cwd: &Path,
    protected: &[(PathBuf, PathBuf)],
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
            if norm_raw == full || norm_raw.starts_with(&format!("{full}/")) {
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
        || protected.iter().any(|(nr, cr)| {
            rel_posix_under(nr, &lex).is_some()
                || rel_posix_under(cr, &canon).is_some()
                || rel_posix_under(nr, &canon).is_some()
        })
    {
        return Err(format!("{op} targeting protected path '{trimmed}'"));
    }
    Ok(())
}

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn find_git_dir(start: &Path) -> Option<PathBuf> {
    let mut cur = start.to_path_buf();
    loop {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file()
            && let Ok(raw) = fs::read_to_string(&dot_git)
            && let Some(rest) = raw.trim().strip_prefix("gitdir:")
        {
            let rel = PathBuf::from(rest.trim());
            let resolved = if rel.is_absolute() {
                rel
            } else {
                cur.join(rel)
            };
            if resolved.is_dir() {
                return Some(resolved);
            }
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn emit_git_rerun_hints(git_dir: &Path, watch_index: bool) {
    let head = git_dir.join("HEAD");
    if head.is_file() {
        println!("cargo:rerun-if-changed={}", head.display());
    }
    let index = git_dir.join("index");
    if watch_index && index.is_file() {
        println!("cargo:rerun-if-changed={}", index.display());
    }

    let common_dir = fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|rel| {
            let p = PathBuf::from(rel);
            if p.is_absolute() { p } else { git_dir.join(p) }
        })
        .unwrap_or_else(|| git_dir.to_path_buf());

    let packed_refs = common_dir.join("packed-refs");
    if packed_refs.is_file() {
        println!("cargo:rerun-if-changed={}", packed_refs.display());
    }

    if let Ok(head_raw) = fs::read_to_string(&head)
        && let Some(ref_rel) = head_raw.trim().strip_prefix("ref:")
    {
        let ref_rel = ref_rel.trim();
        let ref_path = common_dir.join(ref_rel);
        if ref_path.is_file() {
            println!("cargo:rerun-if-changed={}", ref_path.display());
        }
    }
}

fn run_git(manifest_dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .current_dir(manifest_dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn resolve_git_sha(manifest_dir: &Path) -> String {
    if let Some(out) = run_git(manifest_dir, &["rev-parse", "--short=12", "HEAD"]) {
        let trimmed = out.trim();
        if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return trimmed.to_string();
        }
    }
    "unknown".to_string()
}

fn dirty_override() -> Option<&'static str> {
    let raw = env::var("AGYRS_BUILD_GIT_DIRTY").ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some("true"),
        "0" | "false" | "no" => Some("false"),
        "unknown" => Some("unknown"),
        _ => None,
    }
}

fn resolve_git_dirty(manifest_dir: &Path) -> &'static str {
    match run_git(manifest_dir, &["status", "--porcelain"]) {
        Some(out) if out.trim().is_empty() => "false",
        Some(_) => "true",
        None => "unknown",
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=AGYRS_BUILD_GIT_SHA");
    println!("cargo:rerun-if-env-changed=AGYRS_BUILD_GIT_DIRTY");

    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    let sha = env::var("AGYRS_BUILD_GIT_SHA")
        .ok()
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty());
    let dirty = dirty_override();
    println!("cargo:rerun-if-changed=Cargo.toml");
    if (sha.is_none() || dirty.is_none())
        && let Some(git_dir) = find_git_dir(&manifest_dir)
    {
        emit_git_rerun_hints(&git_dir, dirty.is_none());
    }

    let git_sha = sha.unwrap_or_else(|| resolve_git_sha(&manifest_dir));
    let git_dirty = dirty.unwrap_or_else(|| resolve_git_dirty(&manifest_dir));
    let profile = env::var("PROFILE").unwrap_or_else(|_| "unknown".to_string());
    let target = env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());

    println!("cargo:rustc-env=AGYRS_BUILD_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=AGYRS_BUILD_GIT_DIRTY={git_dirty}");
    println!("cargo:rustc-env=AGYRS_BUILD_PROFILE={profile}");
    println!("cargo:rustc-env=AGYRS_BUILD_TARGET={target}");
}

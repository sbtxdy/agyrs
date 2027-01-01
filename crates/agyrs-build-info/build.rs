use std::env;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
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

fn main() {
    println!("cargo:rerun-if-env-changed=AGYRS_BUILD_GIT_SHA");
    println!("cargo:rerun-if-env-changed=AGYRS_BUILD_GIT_DIRTY");
    let sha = env::var("AGYRS_BUILD_GIT_SHA")
        .ok()
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty());
    let dirty = dirty_override();
    if sha.is_none() || dirty.is_none() {
        // Unstaged edits and untracked files can leave both HEAD and the index untouched.
        // This deliberately absent path makes Cargo and mbx re-probe live Git every run.
        let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
        println!(
            "cargo:rerun-if-changed={}",
            out.join("always-probe-git").display()
        );
    }

    let git_sha = sha.or_else(|| {
        git(&["rev-parse", "--short=12", "HEAD"])
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
    });
    let git_dirty = dirty.unwrap_or_else(|| {
        match git(&["status", "--porcelain", "--untracked-files=normal"]) {
            Some(out) if out.trim().is_empty() => "false",
            Some(_) => "true",
            None => "unknown",
        }
    });
    let profile = env::var("PROFILE").expect("Cargo sets PROFILE");
    let target = env::var("TARGET").expect("Cargo sets TARGET");
    println!(
        "cargo:rustc-env=AGYRS_BUILD_GIT_SHA={}",
        git_sha.as_deref().unwrap_or("unknown")
    );
    println!("cargo:rustc-env=AGYRS_BUILD_GIT_DIRTY={git_dirty}");
    println!("cargo:rustc-env=AGYRS_BUILD_PROFILE={profile}");
    println!("cargo:rustc-env=AGYRS_BUILD_TARGET={target}");
}

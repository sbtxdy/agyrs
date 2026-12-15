//! Shell-specific architecture guards for the 7-tier module DAG, facades,
//! production lint overrides, file size limits and mounted test modules.
//! Workspace dependency and native API boundaries live in scripts/hygiene/rust.mjs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_PROD_LINES: usize = 700;

/// Grandfathered production-line ceilings (strictly < 800, ratchet-only: shrink/remove as files drop <= 700).
const PROD_LINE_RATCHET: &[(&str, usize)] = &[];

fn tier_of(module: &str) -> Option<u8> {
    match module {
        "shared" => Some(0),
        "win32" => Some(1),
        "env" | "output" | "audit" => Some(2),
        "exec" => Some(3),
        "jobs" | "diag" => Some(4),
        "session" => Some(5),
        "mcp" | "cli" => Some(6),
        _ => None,
    }
}

fn is_domain_facade_module(module: &str) -> bool {
    matches!(tier_of(module), Some(1..=6))
}

fn is_test_only_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with("_tests.rs") || name == "tests.rs")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Split `content` into production lines before the trailing `mod tests` declaration/block.
/// Reports a violation if non-blank production code appears after a `mod tests;` statement.
fn production_lines<'a>(
    path: &Path,
    rel_posix: &str,
    content: &'a str,
    violations: &mut Vec<String>,
) -> Vec<&'a str> {
    if is_test_only_file(path) {
        return Vec::new();
    }
    let lines: Vec<&'a str> = content.lines().collect();
    let mut cut = lines.len();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed == "mod tests;" {
            let mut start = idx;
            while start > 0 && lines[start - 1].trim_start().starts_with("#[") {
                start -= 1;
            }
            if lines[idx + 1..]
                .iter()
                .any(|tail| !tail.trim().is_empty() && !tail.trim().starts_with("//"))
            {
                violations.push(format!(
                    "{rel_posix}:{} trailing code found after `mod tests;` (keep `mod tests;` at EOF)",
                    idx + 1
                ));
            }
            cut = start;
            break;
        }
        if trimmed.starts_with("mod tests ") || trimmed.starts_with("mod tests{") {
            let mut start = idx;
            while start > 0 && lines[start - 1].trim_start().starts_with("#[") {
                start -= 1;
            }
            cut = start;
            break;
        }
    }
    lines[..cut].to_vec()
}

fn collect_domain_submodules(src_root: &Path) -> BTreeMap<String, BTreeSet<String>> {
    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let Ok(top_entries) = fs::read_dir(src_root) else {
        return map;
    };
    for entry in top_entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_domain_facade_module(name) {
            continue;
        }
        let mut subs = BTreeSet::new();
        if let Ok(children) = fs::read_dir(&path) {
            for child in children.flatten() {
                let cpath = child.path();
                if cpath.is_file()
                    && cpath.extension().and_then(|e| e.to_str()) == Some("rs")
                    && !is_test_only_file(&cpath)
                    && let Some(stem) = cpath.file_stem().and_then(|s| s.to_str())
                    && stem != "mod"
                {
                    subs.insert(stem.to_string());
                } else if cpath.is_dir()
                    && cpath.join("mod.rs").exists()
                    && let Some(sub) = cpath.file_name().and_then(|s| s.to_str())
                {
                    subs.insert(sub.to_string());
                }
            }
        }
        map.insert(name.to_string(), subs);
    }
    map
}

fn normalize_rel(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

fn is_pub_mod_decl(trimmed: &str) -> bool {
    if trimmed.starts_with("pub mod ") {
        return true;
    }
    if let Some(after_pub) = trimmed.strip_prefix("pub(")
        && let Some(close) = after_pub.find(')')
    {
        return after_pub[close + 1..].trim_start().starts_with("mod ");
    }
    false
}

fn take_ident(s: &str) -> &str {
    let end = s
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    &s[..end]
}

fn check_crate_ref(
    rel_posix: &str,
    line_no: usize,
    top_mod: &str,
    from_tier: Option<u8>,
    after_prefix: &str,
    domain_submods: &BTreeMap<String, BTreeSet<String>>,
    violations: &mut Vec<String>,
) {
    let trimmed = after_prefix.trim_start();
    if let Some(brace_inner) = trimmed.strip_prefix('{') {
        let body = brace_inner.split('}').next().unwrap_or(brace_inner);
        for item in body.split(',') {
            let entry = item.trim();
            if !entry.is_empty() {
                check_crate_ref(
                    rel_posix,
                    line_no,
                    top_mod,
                    from_tier,
                    entry,
                    domain_submods,
                    violations,
                );
            }
        }
        return;
    }

    let target = take_ident(trimmed);
    if target.is_empty() || target == top_mod {
        return;
    }
    let Some(to_tier) = tier_of(target) else {
        return;
    };
    if let Some(ft) = from_tier
        && to_tier >= ft
    {
        violations.push(format!(
            "{rel_posix}:{line_no} invalid upward/same-tier dependency `{top_mod}` (T{ft}) -> `{target}` (T{to_tier})"
        ));
    }

    if !is_domain_facade_module(target) {
        return;
    }
    let Some(after_target) = trimmed.get(target.len()..) else {
        return;
    };
    let Some(after_sep) = after_target.strip_prefix("::") else {
        return;
    };
    let Some(subs) = domain_submods.get(target) else {
        return;
    };

    let check_second = |segment: &str, violations: &mut Vec<String>| {
        let second = take_ident(segment.trim_start());
        if subs.contains(second) {
            violations.push(format!(
                "{rel_posix}:{line_no} cross-module deep import `crate::{target}::{second}` (use `crate::{target}::*` facade)"
            ));
        }
    };

    if let Some(brace_inner) = after_sep.trim_start().strip_prefix('{') {
        let body = brace_inner.split('}').next().unwrap_or(brace_inner);
        for item in body.split(',') {
            check_second(item, violations);
        }
    } else {
        check_second(after_sep, violations);
    }
}

/// Record `#[path = "..."]` files mounted immediately under a `#[cfg(test)]` attribute group.
fn collect_mounted_test_files(parent_file: &Path, content: &str, out: &mut BTreeSet<PathBuf>) {
    let lines: Vec<&str> = content.lines().collect();
    let Some(parent_dir) = parent_file.parent() else {
        return;
    };
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("#[path = \"") else {
            continue;
        };
        let Some(rel_name) = rest.strip_suffix("\"]") else {
            continue;
        };
        // Check contiguous attribute block around `#[path = "..."]` for `#[cfg(test)]`.
        let mut lo = idx;
        while lo > 0 && lines[lo - 1].trim().starts_with("#[") {
            lo -= 1;
        }
        let mut hi = idx + 1;
        while hi < lines.len() && lines[hi].trim().starts_with("#[") {
            hi += 1;
        }
        let has_cfg_test = lines[lo..hi].iter().any(|l| l.trim() == "#[cfg(test)]");
        if has_cfg_test {
            out.insert(parent_dir.join(rel_name));
        }
    }
}

#[test]
fn enforces_layered_dag_facades_and_ratchet() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_root, &mut files);
    assert!(!files.is_empty(), "expected Rust source files under src/");

    let domain_submods = collect_domain_submodules(&src_root);
    let ratchet: BTreeMap<&str, usize> = PROD_LINE_RATCHET.iter().copied().collect();
    let mut seen_prod_files: BTreeSet<String> = BTreeSet::new();
    let mut test_only_files: Vec<PathBuf> = Vec::new();
    let mut mounted_test_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut violations = Vec::new();

    for path in files {
        let rel = path.strip_prefix(&src_root).unwrap();
        let rel_posix = normalize_rel(rel);
        let top_mod = rel
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or("");
        let top_mod = top_mod.strip_suffix(".rs").unwrap_or(top_mod);
        let content = fs::read_to_string(&path).unwrap();

        if is_test_only_file(&path) {
            test_only_files.push(path);
            continue;
        }

        collect_mounted_test_files(&path, &content, &mut mounted_test_files);

        if top_mod != "lib" && top_mod != "main" && tier_of(top_mod).is_none() {
            violations.push(format!(
                "{rel_posix}: unregistered top-level module `{top_mod}` (add to tier_of)"
            ));
        }

        let prod_lines = production_lines(&path, &rel_posix, &content, &mut violations);

        seen_prod_files.insert(rel_posix.clone());
        let ceiling = ratchet
            .get(rel_posix.as_str())
            .copied()
            .unwrap_or(MAX_PROD_LINES);
        if prod_lines.len() > ceiling {
            violations.push(format!(
                "{rel_posix}: {} production lines exceeds ceiling {ceiling}",
                prod_lines.len()
            ));
        }

        // Guard 2: no clippy bypass annotations in production code
        for (idx, line) in prod_lines.iter().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if trimmed.contains("allow(clippy::") {
                violations.push(format!("{rel_posix}:{} disallowed clippy bypass", idx + 1));
            }
        }

        // Guard 4a: Tier 1–6 `mod.rs` must keep submodules private (no `pub` / `pub(...)` mod)
        if is_domain_facade_module(top_mod) && rel_posix == format!("{top_mod}/mod.rs") {
            for (idx, line) in prod_lines.iter().enumerate() {
                let trimmed = line.trim();
                if is_pub_mod_decl(trimmed) {
                    violations.push(format!(
                        "{rel_posix}:{} Tier 1-6 submodule must be private `mod` (re-export via `pub use`)",
                        idx + 1
                    ));
                }
            }
        }

        // Guard 3 & 4b: strict downward-only DAG and no cross-module deep submodule imports
        let from_tier = tier_of(top_mod);
        if from_tier.is_some() || top_mod == "main" {
            for (idx, line) in prod_lines.iter().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                for prefix in ["crate::", "agyrs_shell::"] {
                    let mut rest = trimmed;
                    while let Some(pos) = rest.find(prefix) {
                        let after = &rest[pos + prefix.len()..];
                        check_crate_ref(
                            &rel_posix,
                            idx + 1,
                            top_mod,
                            from_tier,
                            after,
                            &domain_submods,
                            &mut violations,
                        );
                        rest = after;
                    }
                }
                if trimmed.contains("agyrs_win32::") {
                    check_crate_ref(
                        &rel_posix,
                        idx + 1,
                        top_mod,
                        from_tier,
                        "win32",
                        &domain_submods,
                        &mut violations,
                    );
                }
            }
        }
    }

    // Guard 6: every `*_tests.rs` / `tests.rs` file must be mounted under `#[cfg(test)]`
    for tf in test_only_files {
        if !mounted_test_files.contains(&tf) {
            let rel_posix = normalize_rel(tf.strip_prefix(&src_root).unwrap());
            violations.push(format!(
                "{rel_posix}: test-only file is not mounted by a `#[cfg(test)] #[path = ...]` declaration"
            ));
        }
    }

    for &(ratchet_file, _) in PROD_LINE_RATCHET {
        if !seen_prod_files.contains(ratchet_file) {
            violations.push(format!(
                "PROD_LINE_RATCHET references missing file `{ratchet_file}` — remove stale entry"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Architecture guard violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn native_modules_stay_within_the_production_line_limit() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates");
    let mut violations = Vec::new();
    for name in ["agyrs-win32", "agyrs-app"] {
        let mut files = Vec::new();
        collect_rs_files(&crates.join(name).join("src"), &mut files);
        assert!(!files.is_empty(), "missing {name} Rust sources");
        for path in files {
            let source = fs::read_to_string(&path).expect("read Rust source");
            let rel = normalize_rel(path.strip_prefix(crates).expect("crate source"));
            let lines = production_lines(&path, &rel, &source, &mut violations);
            if lines.len() > MAX_PROD_LINES {
                violations.push(format!(
                    "{rel}: {} production lines exceed {MAX_PROD_LINES}",
                    lines.len()
                ));
            }
        }
    }
    assert!(violations.is_empty(), "{}", violations.join("\n"));
}

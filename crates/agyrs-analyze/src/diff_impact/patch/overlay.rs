//! Bind each input to one version and build the final, read-only file set.
use super::parse;
use super::{FileDiffStatus, FileVersionPair, ParsedFileDiff};
use crate::diff_impact::callers::{MAX_CALLER_FILE_BYTES, MAX_CALLER_SCAN_FILES};
use crate::workspace_io::walk_repo_files;
use agyrs_core::AstAnalyzer;
use agyrs_core::encoding::{
    BoundedTextRead, RequestedEncoding, normalize_crlf_cow, read_text_file_bounded,
};
use agyrs_core::lang::{is_code_file_for_callers, is_test_path, missing_grammar};
use agyrs_core::paths::{
    canonicalize_best_effort, has_windows_ntfs_ads, is_windows_reserved_device_path,
    rel_posix_under, resolve_checked_path,
};
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint, read_stamped_text_auto_gb};
use std::collections::{BTreeSet, HashSet};
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::time::Instant;

const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
const MAX_SOURCE_BYTES: u64 = 1024 * 1024;

fn checked_path(root: &Path, raw: &str, create: bool) -> Result<String, String> {
    let abs = resolve_checked_path(raw, root)?;
    let outside = || format!("path outside the workspace: {raw}");
    let rel = rel_posix_under(root, &abs).ok_or_else(outside)?;
    if rel.is_empty()
        || has_windows_ntfs_ads(raw)
        || is_windows_reserved_device_path(raw)
        || rel
            .split('/')
            .any(|s| s.ends_with(['.', ' ']) || s.contains(['<', '>', '|', '?', '*', '"', ':']))
    {
        return Err(format!("invalid patch path: {raw}"));
    }
    let mut current = root.to_owned();
    let target = root.join(&rel);
    let mut exists = true;
    for part in rel.split('/') {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_attributes() & 0x400 != 0 {
                    return Err(format!("reparse point in patch path: {raw}"));
                }
                if (current == target && !meta.is_file()) || (current != target && !meta.is_dir()) {
                    return Err(format!("invalid file or parent: {raw}"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                exists = false;
                break;
            }
            Err(e) => return Err(format!("cannot inspect {raw}: {e}")),
        }
    }
    if create && exists {
        return Err(format!("destination already exists: {raw}"));
    }
    if !create && !exists {
        return Err(format!("source does not exist: {raw}"));
    }
    let canon_root = canonicalize_best_effort(root);
    rel_posix_under(&canon_root, &canonicalize_best_effort(&root.join(&rel))).ok_or_else(outside)
}

fn source_text(root: &Path, rel: &str) -> Result<String, String> {
    match read_text_file_bounded(
        &root.join(rel),
        MAX_SOURCE_BYTES,
        RequestedEncoding::Auto,
        true,
    ) {
        Ok(BoundedTextRead::Ok(d)) if !d.raw_content.contains('\0') => Ok(d.raw_content),
        Ok(BoundedTextRead::TooLarge(_)) => Err(format!("{rel} exceeds {MAX_SOURCE_BYTES} bytes")),
        Ok(_) => Err(format!("expected a regular text file: {rel}")),
        Err(e) => Err(format!("cannot read {rel}: {e}")),
    }
}

struct Group<'a> {
    path: String,
    destination: Option<String>,
    sections: Vec<parse::Section<'a>>,
}

fn groups<'a>(root: &Path, patch: &'a str, deadline: Instant) -> Result<Vec<Group<'a>>, String> {
    let mut seen = std::collections::BTreeMap::<String, usize>::new();
    let mut groups: Vec<Group<'a>> = Vec::new();
    for section in parse::parse(patch)? {
        if Instant::now() >= deadline {
            return Err("preview deadline exceeded".into());
        }
        let path = checked_path(root, section.path, section.status == FileDiffStatus::Added)?;
        let destination = section
            .destination
            .map(|p| checked_path(root, p, true))
            .transpose()?;
        let key = path.to_lowercase();
        if let Some(&index) = seen.get(&key) {
            let group = &mut groups[index];
            if group.sections.iter().any(|s| s.block == section.block) {
                return Err(format!("duplicate patch path: {path}"));
            }
            if section.status != FileDiffStatus::Modified
                || group.sections[0].status != FileDiffStatus::Modified
                || group.path != path
            {
                return Err(format!(
                    "conflict P{}/P{}: {path}",
                    group.sections[0].block, section.block
                ));
            }
            group.sections.push(section);
            continue;
        }
        if let Some(dest) = &destination {
            if let Some(&index) = seen.get(&dest.to_lowercase()) {
                let other = groups[index].sections[0].block;
                if other == section.block {
                    return Err(format!("duplicate patch path: {dest}"));
                }
                return Err(format!("conflict P{other}/P{}: {dest}", section.block));
            }
            seen.insert(dest.to_lowercase(), groups.len());
        }
        seen.insert(key, groups.len());
        groups.push(Group {
            path,
            destination,
            sections: vec![section],
        });
    }
    for (name, &index) in &seen {
        for (end, _) in name.match_indices('/') {
            if let Some(&parent) = seen.get(&name[..end]) {
                let a = groups[parent].sections[0].block;
                let b = groups[index].sections[0].block;
                return Err(format!("file used as directory: {name} (P{a}/P{b})"));
            }
        }
    }
    Ok(groups)
}

pub(super) struct Overlay {
    pub pairs: Vec<FileVersionPair>,
    pub owners: Vec<parse::Owners>,
}

pub(super) fn apply(
    root: &Path,
    patch: &str,
    analyzer: &dyn AstAnalyzer,
    deadline: Instant,
) -> Result<Overlay, String> {
    let mut owners = Vec::new();
    let mut pairs = Vec::new();
    for Group {
        path,
        destination,
        sections,
    } in groups(root, patch, deadline)?
    {
        if Instant::now() >= deadline {
            return Err("preview deadline exceeded".into());
        }
        let section = &sections[0];
        let added = section.status == FileDiffStatus::Added;
        let old_text = if added {
            None
        } else {
            Some(source_text(root, &path)?)
        };
        let mut diff = ParsedFileDiff {
            status: section.status,
            old_path: if added { String::new() } else { path.clone() },
            new_path: if section.status == FileDiffStatus::Deleted {
                String::new()
            } else {
                destination.unwrap_or_else(|| path.clone())
            },
            old_oid: None,
            new_oid: None,
            old_ranges: Vec::new(),
            new_ranges: Vec::new(),
            added_lines: 0,
            removed_lines: 0,
            is_binary: false,
        };
        let mut origin = parse::Owners {
            blocks: sections.iter().map(|s| s.block).collect(),
            ..Default::default()
        };
        let new_text = parse::apply(
            &sections,
            &mut origin,
            old_text.as_deref().unwrap_or_default(),
            &mut diff,
            deadline,
        )
        .map_err(|e| format!("{path}: {e}"))?;
        owners.push(origin);
        let ast_supported = [&diff.old_path, &diff.new_path]
            .iter()
            .all(|p| p.is_empty() || analyzer.is_supported_path(&root.join(p)));
        let skipped_reason = [&diff.old_path, &diff.new_path]
            .into_iter()
            .find_map(|p| missing_grammar(analyzer, Path::new(p)))
            .map(agyrs_core::lang::grammar_unavailable);
        pairs.push(FileVersionPair {
            diff,
            old_text,
            new_text,
            ast_supported,
            is_untracked: false,
            skipped_reason,
        });
    }
    Ok(Overlay { pairs, owners })
}

enum Version {
    Stamped(FileFingerprint, FileChangeStamp),
    // Some file systems provide no reliable change clock.
    Text(String),
}

pub(super) fn validate_sources(
    root: &Path,
    pairs: &[FileVersionPair],
    snapshot: &Snapshot,
    deadline: Instant,
) -> Result<(), String> {
    for (rel, version) in &snapshot.versions {
        if Instant::now() >= deadline {
            return Err("preview deadline exceeded while validating input versions".into());
        }
        let path = root.join(rel);
        let matches = match version {
            Version::Stamped(fp, stamp) => {
                FileChangeStamp::probe_regular_file(&path) == Some((*fp, *stamp))
            }
            Version::Text(original) => read_stamped_text_auto_gb(&path, MAX_CALLER_FILE_BYTES)
                .is_some_and(|(current, _, _)| current == *original),
        };
        if !matches {
            return Err(format!(
                "source changed during preview: {rel}; retry with current text"
            ));
        }
    }
    for pair in pairs {
        if Instant::now() >= deadline {
            return Err("preview deadline exceeded while validating input versions".into());
        }
        let diff = &pair.diff;
        if let Some(original) = &pair.old_text {
            let rel = checked_path(root, &diff.old_path, false)?;
            if source_text(root, &rel)? != *original {
                return Err(format!(
                    "source changed during preview: {rel}; retry with current text"
                ));
            }
        }
        if matches!(diff.status, FileDiffStatus::Added | FileDiffStatus::Renamed) {
            checked_path(root, &diff.new_path, true)?;
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub files: Vec<(String, String)>,
    pub known: HashSet<String>,
    pub missing_grammars: BTreeSet<&'static str>,
    versions: Vec<(String, Version)>,
    pub partial: bool,
}

pub(super) fn snapshot(
    root: &Path,
    pairs: &[FileVersionPair],
    analyzer: &dyn AstAnalyzer,
    deadline: Instant,
) -> Snapshot {
    let mut result = Snapshot::default();
    let mut touched = HashSet::new();
    let mut remaining = MAX_SNAPSHOT_BYTES;
    // Reserve all edited files first, even when a large repository hits the scan limit.
    for pair in pairs {
        touched.insert(pair.diff.old_path.to_lowercase());
        if let Some(text) = &pair.new_text {
            let rel = &pair.diff.new_path;
            touched.insert(rel.to_lowercase());
            result.known.insert(rel.clone());
            remaining = remaining.saturating_sub(text.len());
            result
                .files
                .push((rel.clone(), normalize_crlf_cow(text).into_owned()));
        }
    }
    let walked = walk_repo_files(root, root, MAX_CALLER_SCAN_FILES, deadline, |path, rel| {
        is_code_file_for_callers(path) || is_test_path(Path::new(rel)) || super::is_config(path)
    });
    result.partial = walked.truncated;
    for wf in walked.files {
        if Instant::now() >= deadline || remaining == 0 {
            result.partial = true;
            break;
        }
        if touched.contains(&wf.rel_path.to_lowercase()) {
            continue;
        }
        result.known.insert(wf.rel_path.clone());
        if let Some(name) = missing_grammar(analyzer, &wf.abs_path) {
            result.missing_grammars.insert(name);
            continue;
        }
        if !analyzer.is_supported_path(&wf.abs_path) || !is_code_file_for_callers(&wf.abs_path) {
            continue;
        }
        let limit = MAX_CALLER_FILE_BYTES.min(remaining as u64);
        let Some((text, fp, stamp)) = read_stamped_text_auto_gb(&wf.abs_path, limit) else {
            result.partial = true;
            continue;
        };
        let version = if stamp == FileChangeStamp::default() {
            Version::Text(text.clone())
        } else {
            Version::Stamped(fp, stamp)
        };
        result.versions.push((wf.rel_path.clone(), version));
        remaining = remaining.saturating_sub(text.len());
        result
            .files
            .push((wf.rel_path, normalize_crlf_cow(&text).into_owned()));
    }
    result
}

#[cfg(test)]
#[test]
fn patch_impact_keeps_hunk_coordinates_and_prioritizes_exact_context() {
    use crate::tests::TempDirGuard;
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::time::Duration;

    let ws = TempDirGuard::new("patch-coordinates");
    ws.write("api.ts", "  // mark\r\n// mark\r\n  // ‘old’\r\n");
    let patch = "*** Begin Patch
*** Update File: api.ts
@@
+// first tail
@@
-// mark
+// replaced
@@
 // 'old'
+// second tail
*** End Patch";
    let pairs = apply(
        ws.path(),
        patch,
        &TreeSitterAstAnalyzer,
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    let pair = &pairs.pairs[0];
    assert_eq!(
        pair.new_text.as_deref(),
        Some("  // mark\r\n// replaced\r\n  // ‘old’\r\n// first tail\r\n// second tail\r\n")
    );
    assert_eq!(pair.diff.old_ranges[0].start, 2);
    assert_eq!(pair.diff.new_ranges[0].start, 2);
    assert_eq!(
        (pair.diff.new_ranges[1].start, pair.diff.new_ranges[1].end),
        (4, 5)
    );
}

#[cfg(test)]
#[test]
fn patch_impact_rejects_drift_in_unchanged_callers_and_tests() {
    use crate::tests::TempDirGuard;
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::time::Duration;

    let ws = TempDirGuard::new("patch-drift");
    let deadline = Instant::now() + Duration::from_secs(10);
    for rel in ["consumer.ts", "api.test.ts"] {
        ws.write(rel, "greet('old');\n");
        let path = ws.path().join(rel);
        let modified = path.metadata().unwrap().modified().unwrap();
        let captured = snapshot(ws.path(), &[], &TreeSitterAstAnalyzer, deadline);
        validate_sources(ws.path(), &[], &captured, deadline).unwrap();
        ws.write(rel, "greet('new');\n");
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let error = validate_sources(ws.path(), &[], &captured, deadline).unwrap_err();
        assert!(error.contains(rel), "{error}");
    }
}

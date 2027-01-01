//! Path safety guards, per-path edit merging, and batch destination collision checks.

use crate::commit::fs_ops::{
    canonicalize_link_path, canonicalize_target_path, find_matching_read_only_dir,
    is_git_internal_path, is_path_within_dir, resolve_windows_short_alias_path,
};
use crate::commit::identity::{PathIdentity, resolve_path_identity};
use crate::types::{
    AstEdit, EditHunk, FileEditInput, MergedEditEntry, SymbolEditKind, SymbolEditOp,
};
use agyrs_core::paths::{
    has_windows_ntfs_ads, is_windows_reserved_device_path, is_windows_unc_path, normalize_lexical,
    rel_posix_under, resolve_checked_path, strip_windows_verbatim, to_posix_path,
    to_windows_io_path,
};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

fn components_eq(a: Component<'_>, b: Component<'_>) -> bool {
    match (a, b) {
        (Component::RootDir, Component::RootDir) => true,
        (Component::Prefix(pa), Component::Prefix(pb)) => pa
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&pb.as_os_str().to_string_lossy()),
        (Component::Normal(na), Component::Normal(nb)) => na
            .to_string_lossy()
            .eq_ignore_ascii_case(&nb.to_string_lossy()),
        _ => false,
    }
}

fn relative_external_posix(base: &Path, target: &Path) -> Option<String> {
    let base_comps: Vec<Component<'_>> = base.components().collect();
    let target_comps: Vec<Component<'_>> = target.components().collect();
    let mut common = 0usize;
    while common < base_comps.len()
        && common < target_comps.len()
        && components_eq(base_comps[common], target_comps[common])
    {
        common += 1;
    }
    if common == 0 {
        return None;
    }
    if !base_comps[common..]
        .iter()
        .all(|c| matches!(c, Component::Normal(_)))
        || !target_comps[common..]
            .iter()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return None;
    }
    let up_count = base_comps.len() - common;
    if up_count == 0 && target_comps.len() == common {
        return None;
    }
    let mut parts = Vec::with_capacity(up_count + (target_comps.len() - common));
    parts.resize(up_count, "..".to_string());
    for comp in &target_comps[common..] {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    Some(parts.join("/"))
}

fn format_edit_display_path(base_cwd: &Path, abs_path: &Path) -> String {
    let norm_base = strip_windows_verbatim(normalize_lexical(base_cwd));
    let norm_target = strip_windows_verbatim(normalize_lexical(abs_path));
    if let Some(rel) = rel_posix_under(&norm_base, &norm_target).filter(|s| !s.is_empty()) {
        return rel;
    }
    if let Some(rel) = relative_external_posix(&norm_base, &norm_target) {
        return rel;
    }
    to_posix_path(&norm_target.to_string_lossy())
}

fn check_outside_cwd_boundary(
    abs_path: &Path,
    chosen: &Path,
    extra_target_to_check: Option<&Path>,
    roots: &[(PathBuf, PathBuf)],
    rel_path: &str,
    verb: &str,
) -> Result<(), String> {
    let mut via_symlink = "";
    for (norm, canon) in roots {
        let canon_ok = is_path_within_dir(chosen, canon)
            && extra_target_to_check.is_none_or(|other| is_path_within_dir(other, canon));
        if crate::commit::fs_ops::is_within_boundary_root(abs_path, norm, canon, canon_ok) {
            if canon_ok {
                return Ok(());
            }
            via_symlink = " (resolved target escapes cwd via symlink)";
        }
    }
    Err(format!(
        "{rel_path}: refusing to {verb} outside workspace cwd and configured writable directories{via_symlink}. Use --writable-dir DIR, AGYRS_WRITABLE_DIRS, or AGYRS_ALLOW_OUTSIDE_CWD=1."
    ))
}

fn resolve_safe_paths(
    abs_path: &Path,
    rel_path: &str,
    operates_on_link: bool,
    check_extra_boundary: bool,
    is_rename: bool,
    boundary: Option<&[(PathBuf, PathBuf)]>,
    read_only_dirs: &[(PathBuf, PathBuf)],
) -> Result<PathBuf, String> {
    if is_windows_reserved_device_path(&abs_path.to_string_lossy()) {
        let dev_verb = if is_rename { "rename into" } else { "access" };
        return Err(format!(
            "{rel_path}: refusing to {dev_verb} Windows reserved device name path"
        ));
    }
    if has_windows_ntfs_ads(&abs_path.to_string_lossy()) {
        let verb = if is_rename { "rename into" } else { "modify" };
        let ads_verb = if operates_on_link { verb } else { "modify" };
        return Err(format!(
            "{rel_path}: refusing to {ads_verb} Windows NTFS alternate data stream path (contains ':')"
        ));
    }
    // Fail closed lexically before any symlink_metadata/canonicalize I/O on external UNC shares
    // so out-of-workspace SMB paths never trigger network stalls or NTLM auth probes.
    if let Some(bound) = boundary
        && is_windows_unc_path(&abs_path.to_string_lossy())
        && !bound.iter().any(|(norm, canon)| {
            is_path_within_dir(abs_path, norm) || is_path_within_dir(abs_path, canon)
        })
    {
        let verb = if is_rename { "rename into" } else { "modify" };
        return Err(format!(
            "{rel_path}: refusing to {verb} outside workspace cwd and configured writable directories. Use --writable-dir DIR, AGYRS_WRITABLE_DIRS, or AGYRS_ALLOW_OUTSIDE_CWD=1."
        ));
    }
    let is_leaf_symlink = fs::symlink_metadata(to_windows_io_path(abs_path).as_ref())
        .is_ok_and(|m| m.file_type().is_symlink());
    let (chosen, extra_check) = if is_leaf_symlink {
        let link_path = canonicalize_link_path(abs_path);
        let real_path = canonicalize_target_path(abs_path);
        if operates_on_link {
            (link_path, Some(real_path))
        } else {
            (real_path, Some(link_path))
        }
    } else if operates_on_link {
        let link_path = canonicalize_link_path(abs_path);
        let resolved = resolve_windows_short_alias_path(&link_path).unwrap_or(link_path);
        (resolved, None)
    } else {
        (canonicalize_target_path(abs_path), None)
    };
    let git_blocked = is_git_internal_path(&chosen)
        || extra_check
            .as_deref()
            .is_some_and(|other| other != chosen.as_path() && is_git_internal_path(other));
    if git_blocked {
        let git_verb = if is_rename { "rename into" } else { "modify" };
        return Err(format!(
            "{rel_path}: refusing to {git_verb} Git internal metadata path (.git)"
        ));
    }
    if let Some(bound) = boundary {
        let verb = if is_rename { "rename into" } else { "modify" };
        let extra_to_check = check_extra_boundary
            .then_some(extra_check.as_deref())
            .flatten();
        check_outside_cwd_boundary(abs_path, &chosen, extra_to_check, bound, rel_path, verb)?;
    }
    if let Some(ro_dir) =
        find_matching_read_only_dir(abs_path, &chosen, extra_check.as_deref(), read_only_dirs)
    {
        let verb = if is_rename { "rename into" } else { "modify" };
        let ro_display = to_posix_path(&ro_dir.to_string_lossy());
        return Err(format!(
            "{rel_path}: refusing to {verb} inside read-only directory ({ro_display})"
        ));
    }
    Ok(chosen)
}

fn collect_entries_and_check_collisions(
    merged_order: &[PathIdentity],
    mut merged_by_path: HashMap<PathIdentity, MergedEditEntry>,
    create_order: &[PathIdentity],
    mut creates_by_path: HashMap<PathIdentity, MergedEditEntry>,
    errors: &mut Vec<String>,
) -> Vec<MergedEditEntry> {
    let mut vacated_keys = HashSet::new();
    for (src_key, item) in &merged_by_path {
        if item.delete {
            vacated_keys.insert(src_key.clone());
        } else if let Some(ref ren_target) = item.rename_target_path
            && resolve_path_identity(ren_target, false) != *src_key
        {
            vacated_keys.insert(src_key.clone());
        }
    }

    for create_key in create_order {
        if let Some(create_item) = creates_by_path.get(create_key)
            && let Some(existing) = merged_by_path.get(create_key)
            && !vacated_keys.contains(create_key)
        {
            errors.push(format!(
                "edits[{}] {}: duplicate entries cannot mix 'create' with other edits (edits[{}] {})",
                create_item.request_indices[0],
                create_item.rel_path,
                existing.request_indices[0],
                existing.rel_path
            ));
            // Don't report this rejected create again as a destination conflict.
            creates_by_path.remove(create_key);
        }
    }

    let (mut deletes, mut renames, mut hunks_only, mut creates) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for key in merged_order {
        if let Some(entry) = merged_by_path.remove(key) {
            if entry.delete {
                deletes.push(entry);
            } else if entry.rename_target_path.is_some() {
                renames.push(entry);
            } else {
                hunks_only.push(entry);
            }
        }
    }
    for key in create_order {
        if let Some(entry) = creates_by_path.remove(key) {
            creates.push(entry);
        }
    }

    let mut all_entries =
        Vec::with_capacity(deletes.len() + renames.len() + hunks_only.len() + creates.len());
    all_entries.extend(deletes);
    all_entries.extend(renames);
    all_entries.extend(hunks_only);
    all_entries.extend(creates);

    let mut claimed_dest_owners: HashMap<PathIdentity, String> = HashMap::new();
    for item in &all_entries {
        if item.delete {
            continue;
        }
        if !item.ast_ops.is_empty()
            && (item.rename_target_path.is_some()
                || item.hunks.iter().any(|hunk| hunk.patch_anchor.is_some()))
        {
            errors.push(format!(
                "{}: 'ast' cannot be combined with 'rename_to' or 'patch' on the same file",
                item.rel_path
            ));
        }
        let (final_dest, follow_symlinks) = match item.rename_target_path.as_deref() {
            Some(ren) => (ren, false),
            None => (item.write_target_path.as_path(), item.create.is_none()),
        };
        let dest_key = resolve_path_identity(final_dest, follow_symlinks);
        if let Some(prev_owner) = claimed_dest_owners.get(&dest_key) {
            let dest_label = item.rename_rel_path.as_deref().unwrap_or(&item.rel_path);
            errors.push(format!(
                "{}: destination '{dest_label}' conflicts with another edit ({prev_owner}) in the same batch",
                item.rel_path
            ));
        } else {
            claimed_dest_owners.insert(dest_key, item.rel_path.clone());
        }
    }

    all_entries
}

struct ValidatedEntry {
    expected_rev: Option<String>,
    ast: Option<AstEdit>,
    abs_path: PathBuf,
    write_target_path: PathBuf,
    path_key: PathIdentity,
    rel_path: String,
    create: Option<String>,
    overwrite: bool,
    allow_truncation: bool,
    delete: bool,
    rename_to_abs: Option<PathBuf>,
    rename_target_path: Option<PathBuf>,
    rename_rel_path: Option<String>,
    hunks: Vec<EditHunk>,
    symbol_ops: Vec<SymbolEditOp>,
}

fn validate_single_entry(
    i: usize,
    entry: FileEditInput,
    effective_base: &Path,
    boundary: Option<&[(PathBuf, PathBuf)]>,
    read_only_dirs: &[(PathBuf, PathBuf)],
) -> Result<ValidatedEntry, String> {
    if entry.path.trim().is_empty() || entry.path.contains('\0') {
        return Err(format!("edits[{i}]: 'path' must be a non-empty string"));
    }
    let raw_path = entry.path;
    if raw_path.ends_with('/') || raw_path.ends_with('\\') {
        return Err(format!(
            "{raw_path}: 'path' looks like a directory path (trailing separator)"
        ));
    }
    let abs_path = resolve_checked_path(&raw_path, effective_base).map_err(|err| {
        let detail = err.strip_prefix("Error: ").unwrap_or(&err);
        format!("{raw_path}: {detail}")
    })?;
    let rel_path = format_edit_display_path(effective_base, &abs_path);

    let resolved_rename_abs = if let Some(ref raw_ren) = entry.rename_to {
        if raw_ren.trim().is_empty() || raw_ren.contains('\0') {
            return Err(format!(
                "{rel_path}: 'rename_to' must be a non-empty string path"
            ));
        }
        if raw_ren.ends_with('/') || raw_ren.ends_with('\\') {
            return Err(format!(
                "{rel_path}: 'rename_to' looks like a directory path (trailing separator)"
            ));
        }
        let p = resolve_checked_path(raw_ren, effective_base).map_err(|err| {
            let detail =
                err.strip_prefix("Error: ")
                    .unwrap_or(&err)
                    .replacen("path ", "'rename_to' ", 1);
            format!("{rel_path}: {detail}")
        })?;
        Some(p)
    } else {
        None
    };

    let expected_rev = match entry.expected_rev {
        Some(rev) if rev.len() == 12 && rev.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Some(rev.to_ascii_lowercase())
        }
        Some(_) => return Err(format!("{rel_path}: 'expected_rev' must be 12 hex digits")),
        None => None,
    };
    let has_create = entry.create.is_some();
    let has_replace_symbol = entry.replace_symbol.is_some();
    let has_insert_symbol = entry.insert_symbol.is_some();
    let has_symbol_op = has_replace_symbol || has_insert_symbol;
    if has_replace_symbol && has_insert_symbol {
        return Err(format!(
            "{rel_path}: 'replace_symbol' and 'insert_symbol' cannot be combined"
        ));
    }
    if !entry.symbol_edits.is_empty() && entry.patch.is_some() {
        return Err(format!(
            "{rel_path}: 'symbol_edits' cannot be combined with 'patch'"
        ));
    }
    let (hunks, mut symbol_ops) = if has_symbol_op {
        let op_name = if has_replace_symbol {
            "replace_symbol"
        } else {
            "insert_symbol"
        };
        if entry.patch.is_some() || has_create || entry.delete {
            return Err(format!(
                "{rel_path}: '{op_name}' cannot be combined with 'patch', 'create', or 'delete'"
            ));
        }
        let raw_sym = entry
            .replace_symbol
            .as_deref()
            .or(entry.insert_symbol.as_deref())
            .unwrap_or("");
        let trimmed_sym = raw_sym.trim();
        if trimmed_sym.is_empty() {
            return Err(format!(
                "{rel_path}: '{op_name}' must be a non-empty string"
            ));
        }
        let mut payloads = entry.hunks.into_iter();
        let Some(payload) = payloads.next() else {
            return Err(format!(
                "{rel_path}: '{op_name}' requires a single 'replacement' payload"
            ));
        };
        if payload.patch_anchor.is_some()
            || !payload.target.is_empty()
            || payload.end_target.is_some()
            || payload.start_line.is_some()
            || payload.end_line.is_some()
            || payload.symbol.is_some()
            || payload.replace_all
            || payload.ignore_indentation
            || payload.regex
            || payload.regex_flags.is_some()
        {
            return Err(format!(
                "{rel_path}: '{op_name}' cannot be combined with hunk matching fields"
            ));
        }
        let kind = if has_replace_symbol {
            if payload.insert.is_some() {
                return Err(format!(
                    "{rel_path}: 'replace_symbol' cannot be combined with 'insert'"
                ));
            }
            SymbolEditKind::Replace
        } else {
            let Some(mode) = payload.insert else {
                return Err(format!(
                    "{rel_path}: 'insert_symbol' requires 'insert' to be \"before\" or \"after\""
                ));
            };
            SymbolEditKind::Insert(mode)
        };
        (
            payloads.collect(),
            vec![SymbolEditOp {
                symbol: trimmed_sym.to_owned(),
                kind,
                replacement: payload.replacement,
            }],
        )
    } else if let Some(patch) = entry.patch {
        if has_create || entry.delete || !entry.hunks.is_empty() {
            return Err(format!(
                "{rel_path}: 'patch' cannot be combined with 'hunks', 'create', or 'delete'"
            ));
        }
        let mut parsed_hunks = crate::parse::patch_parse::parse_patch(&patch)
            .map_err(|err| format!("{rel_path}: {err}"))?;
        if entry.ignore_indentation {
            for h in &mut parsed_hunks {
                h.ignore_indentation = true;
            }
        }
        (parsed_hunks, Vec::new())
    } else {
        (entry.hunks, Vec::new())
    };
    symbol_ops.extend(entry.symbol_edits);
    if symbol_ops.iter().any(|op| op.symbol.trim().is_empty()) {
        return Err(format!(
            "{rel_path}: 'symbol_edits' requires non-empty names"
        ));
    }
    let has_text_edits = !hunks.is_empty() || !symbol_ops.is_empty() || entry.ast.is_some();
    let has_delete = entry.delete;
    let has_rename = resolved_rename_abs.is_some();

    if !has_create && !has_text_edits && !has_delete && !has_rename {
        return Err(format!(
            "{rel_path}: must specify 'target' with 'replacement', 'hunks', 'patch', 'config_path', 'ast', 'symbol_edits', 'replace_symbol', 'insert_symbol', 'delete_symbol', 'create', 'delete: true', or 'rename_to'"
        ));
    }
    if has_delete && has_create {
        return Err(format!(
            "{rel_path}: 'delete: true' cannot be combined with 'create'"
        ));
    }
    if (has_delete || has_create) && (has_text_edits || has_rename) {
        let operation = if has_delete { "delete: true" } else { "create" };
        let conflict = if has_rename {
            "rename_to"
        } else if !symbol_ops.is_empty() {
            "symbol_edits"
        } else if entry.ast.is_some() {
            "ast"
        } else if hunks.iter().any(|h| h.config_path.is_some()) {
            "config_path"
        } else {
            "hunks"
        };
        return Err(format!(
            "{rel_path}: '{operation}' cannot be combined with '{conflict}'"
        ));
    }

    if entry.allow_truncation && !(has_create && entry.overwrite) {
        return Err(format!(
            "{rel_path}: 'allow_truncation: true' requires 'create' and 'overwrite: true' on the same edit"
        ));
    }
    let operates_on_link = has_create || has_delete || has_rename;
    let write_target_path = resolve_safe_paths(
        &abs_path,
        &rel_path,
        operates_on_link,
        has_text_edits,
        false,
        boundary,
        read_only_dirs,
    )?;
    let path_key = resolve_path_identity(&write_target_path, !operates_on_link);

    if has_create {
        return Ok(ValidatedEntry {
            expected_rev,
            ast: None,
            abs_path,
            write_target_path,
            path_key,
            rel_path,
            create: entry.create,
            overwrite: entry.overwrite,
            allow_truncation: entry.allow_truncation,
            delete: false,
            rename_to_abs: None,
            rename_target_path: None,
            rename_rel_path: None,
            hunks: Vec::new(),
            symbol_ops: Vec::new(),
        });
    }

    let mut rename_to_abs = None;
    let mut rename_target_path = None;
    let mut rename_rel_path = None;
    if let Some(ren_abs) = resolved_rename_abs {
        let ren_link = resolve_safe_paths(
            &ren_abs,
            &rel_path,
            true,
            false,
            true,
            boundary,
            read_only_dirs,
        )?;
        rename_rel_path = Some(format_edit_display_path(effective_base, &ren_abs));
        rename_target_path = Some(ren_link);
        rename_to_abs = Some(ren_abs);
    }

    Ok(ValidatedEntry {
        expected_rev,
        ast: entry.ast,
        abs_path,
        write_target_path,
        path_key,
        rel_path,
        create: None,
        overwrite: entry.overwrite,
        allow_truncation: entry.allow_truncation,
        delete: has_delete,
        rename_to_abs,
        rename_target_path,
        rename_rel_path,
        hunks,
        symbol_ops,
    })
}

pub(crate) fn merge_and_validate_entries(
    edits: Vec<FileEditInput>,
    norm_base: &Path,
    boundary: Option<&[(PathBuf, PathBuf)]>,
    read_only_dirs: &[(PathBuf, PathBuf)],
) -> (Vec<MergedEditEntry>, Vec<String>) {
    let effective_base = norm_base;
    let validated: Vec<Result<ValidatedEntry, String>> = if edits.len() >= 4 {
        edits
            .into_par_iter()
            .enumerate()
            .map(|(i, entry)| {
                validate_single_entry(i, entry, effective_base, boundary, read_only_dirs)
            })
            .collect()
    } else {
        edits
            .into_iter()
            .enumerate()
            .map(|(i, entry)| {
                validate_single_entry(i, entry, effective_base, boundary, read_only_dirs)
            })
            .collect()
    };

    let mut merged_by_path: HashMap<PathIdentity, MergedEditEntry> = HashMap::new();
    let mut merged_order: Vec<PathIdentity> = Vec::new();
    let mut creates_by_path: HashMap<PathIdentity, MergedEditEntry> = HashMap::new();
    let mut create_order: Vec<PathIdentity> = Vec::new();
    let mut errors = Vec::new();

    for (idx, outcome) in validated.into_iter().enumerate() {
        let entry = match outcome {
            Ok(v) => v,
            Err(err) => {
                errors.push(err);
                continue;
            }
        };

        if entry.create.is_some() {
            if let Some(existing) = creates_by_path.get(&entry.path_key) {
                errors.push(format!(
                    "edits[{idx}] {}: duplicate create for the same path as edits[{}] {}",
                    entry.rel_path, existing.request_indices[0], existing.rel_path
                ));
                continue;
            }
            create_order.push(entry.path_key.clone());
            creates_by_path.insert(
                entry.path_key,
                MergedEditEntry {
                    request_indices: vec![idx],
                    expected_rev: entry.expected_rev,
                    abs_path: entry.abs_path,
                    write_target_path: entry.write_target_path,
                    rel_path: entry.rel_path,
                    create: entry.create,
                    overwrite: entry.overwrite,
                    allow_truncation: entry.allow_truncation,
                    delete: false,
                    rename_to_abs: None,
                    rename_target_path: None,
                    rename_rel_path: None,
                    hunks: Vec::new(),
                    symbol_ops: Vec::new(),
                    ast_ops: Vec::new(),
                },
            );
            continue;
        }

        let has_delete = entry.delete;
        let has_rename = entry.rename_target_path.is_some();
        if let Some(existing) = merged_by_path.get_mut(&entry.path_key) {
            if (existing
                .hunks
                .iter()
                .any(|hunk| hunk.patch_anchor.is_some())
                && !entry.symbol_ops.is_empty())
                || (!existing.symbol_ops.is_empty()
                    && entry.hunks.iter().any(|hunk| hunk.patch_anchor.is_some()))
            {
                errors.push(format!(
                    "{}: duplicate entries cannot mix symbol edits with 'patch'",
                    entry.rel_path
                ));
                continue;
            }
            if let Some(rev) = entry.expected_rev {
                if existing
                    .expected_rev
                    .as_ref()
                    .is_some_and(|old| old != &rev)
                {
                    errors.push(format!(
                        "{}: conflicting 'expected_rev' across duplicate entries",
                        entry.rel_path
                    ));
                    continue;
                }
                existing.expected_rev = Some(rev);
            }
            if has_delete || existing.delete {
                errors.push(format!(
                    "{}: duplicate entries cannot mix 'delete' with other edits",
                    entry.rel_path
                ));
                continue;
            }
            if has_rename {
                if let Some(ref prev_ren) = existing.rename_target_path
                    && entry.rename_target_path.as_deref().is_none_or(|cur| {
                        resolve_path_identity(cur, false) != resolve_path_identity(prev_ren, false)
                    })
                {
                    errors.push(format!(
                        "{}: conflicting 'rename_to' destinations across duplicate entries",
                        entry.rel_path
                    ));
                    continue;
                }
                existing.rename_to_abs = entry.rename_to_abs;
                existing.rename_target_path = entry.rename_target_path;
                existing.rename_rel_path = entry.rename_rel_path;
                existing.overwrite |= entry.overwrite;
            }
            existing.request_indices.push(idx);
            existing.ast_ops.extend(entry.ast);
            if !entry.hunks.is_empty() {
                existing.hunks.extend(entry.hunks);
            }
            if !entry.symbol_ops.is_empty() {
                existing.symbol_ops.extend(entry.symbol_ops);
            }
        } else {
            merged_order.push(entry.path_key.clone());
            merged_by_path.insert(
                entry.path_key,
                MergedEditEntry {
                    request_indices: vec![idx],
                    expected_rev: entry.expected_rev,
                    abs_path: entry.abs_path,
                    write_target_path: entry.write_target_path,
                    rel_path: entry.rel_path,
                    create: None,
                    overwrite: entry.overwrite,
                    allow_truncation: entry.allow_truncation,
                    delete: has_delete,
                    rename_to_abs: entry.rename_to_abs,
                    rename_target_path: entry.rename_target_path,
                    rename_rel_path: entry.rename_rel_path,
                    hunks: entry.hunks,
                    symbol_ops: entry.symbol_ops,
                    ast_ops: entry.ast.into_iter().collect(),
                },
            );
        }
    }

    let all_entries = collect_entries_and_check_collisions(
        &merged_order,
        merged_by_path,
        &create_order,
        creates_by_path,
        &mut errors,
    );
    (all_entries, errors)
}

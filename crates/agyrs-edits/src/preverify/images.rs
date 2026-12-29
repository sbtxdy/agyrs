//! Small, explicit workspaces. Borrow planned output bytes to seed the candidate.
use super::evidence::CheckedFile;
use super::{BYTE_LIMIT, MAX_PREVERIFY_FILES, Spec, check_cancelled, input, runner};
use crate::commit::fs_ops::is_path_within_dir;
use crate::commit::identity::entry_path_key;
use crate::types::{DiskSnapshot, PlanOp, PlannedWrite, PreparedBatch};
use crate::{EditServices, FileIdentity, query_file_identity};
use agyrs_core::rev::sha256_hex;
use agyrs_win32::win32::pin_directory;
use std::{
    fs::File,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

pub(super) fn digest(bytes: Option<&[u8]>) -> String {
    bytes.map(sha256_hex).unwrap_or_default()
}

pub(super) fn pin_workspace(root: &Path) -> Result<(File, FileIdentity), String> {
    let pin =
        pin_directory(root).map_err(|err| format!("Cannot pin preverification root: {err}"))?;
    input::check_workspace(root)?;
    let identity = query_file_identity(root, false)
        .map_err(|err| err.to_string())?
        .ok_or("Missing preverification root identity.")?;
    Ok((pin, identity))
}

struct Source {
    path: String,
    target: bool,
    before: Option<Vec<u8>>,
}

type Images<'a> = Vec<(&'a str, &'a [u8])>;

#[derive(Clone, Copy)]
pub(super) struct Scope {
    pub identity: FileIdentity,
    pub declared: bool,
}

pub(super) fn workspace_allowed(
    root: &Path,
    services: EditServices<'_>,
    require_declared: bool,
) -> bool {
    let roots = services.checkpoint_roots;
    if roots.is_empty() {
        return !require_declared;
    }
    let key = entry_path_key(root);
    roots.iter().any(|dir| entry_path_key(dir) == key)
        && !roots
            .iter()
            .any(|dir| is_path_within_dir(root, dir) && entry_path_key(dir) != key)
}

pub(super) fn check_scope(
    batch: &PreparedBatch,
    services: EditServices<'_>,
    require_declared: bool,
) -> Result<(), String> {
    let root = &batch.canon_base;
    if entry_path_key(&batch.norm_base) != entry_path_key(root)
        || !workspace_allowed(root, services, require_declared)
    {
        return Err("Use a canonical workspace root as cwd for preverification.".into());
    }
    Ok(())
}

pub(super) struct Frozen {
    _root: File,
    pub scope: Scope,
    pub roots: Vec<PathBuf>,
    files: Vec<Source>,
}

impl Frozen {
    pub(super) fn capture(
        batch: &PreparedBatch,
        spec: &Spec,
        services: EditServices<'_>,
    ) -> Result<Self, String> {
        let root = &batch.canon_base;
        check_scope(batch, services, false)?;
        let (pin, identity) = pin_workspace(root)?;
        let mut roots: Vec<_> = batch
            .writable_roots
            .iter()
            .map(|(_, path)| path.clone())
            .collect();
        roots.extend_from_slice(services.checkpoint_roots);
        let mut files: Vec<Source> = Vec::new();
        let mut bytes = 0usize;
        let targets = batch
            .all_entries
            .iter()
            .flat_map(|entry| std::iter::once(&entry.rel_path).chain(entry.rename_rel_path.iter()));
        for (name, target) in targets
            .map(|p| (p, true))
            .chain(spec.inputs.iter().map(|p| (p, false)))
        {
            check_cancelled(services.cancel)?;
            if batch.format
                && name
                    .rsplit('/')
                    .next()
                    .is_some_and(|leaf| leaf.eq_ignore_ascii_case(".rustfmt.toml"))
            {
                return Err("Use an explicit rustfmt.toml beside the Rust source. Hidden configuration cannot be used for preverification.".into());
            }
            input::validate_path(name)?;
            let key = entry_path_key(Path::new(name));
            if target && key == entry_path_key(Path::new(&spec.test)) {
                return Err("The preverification test must be unchanged.".into());
            }
            if let Some(prior) = files
                .iter()
                .find(|file| entry_path_key(Path::new(&file.path)) == key)
            {
                if prior.path != *name {
                    return Err(format!("Ambiguous preverification path: {name}"));
                }
                continue;
            }
            if files.len() == MAX_PREVERIFY_FILES {
                return Err(
                    "Preverification accepts at most 24 paths including edit targets.".into(),
                );
            }
            let before = input::read(root, name, target)?;
            if before.is_none() && !target {
                return Err(format!("Missing preverification input: {name}"));
            }
            bytes += before.as_ref().map_or(0, Vec::len) * if target { 1 } else { 2 };
            if bytes > BYTE_LIMIT {
                return Err("Preverification inputs exceed 16 MiB.".into());
            }
            files.push(Source {
                path: name.clone(),
                target,
                before,
            });
        }
        Ok(Self {
            _root: pin,
            scope: Scope {
                identity,
                declared: !services.checkpoint_roots.is_empty(),
            },
            roots,
            files,
        })
    }

    pub(super) fn dependencies(&self) -> Vec<String> {
        self.files
            .iter()
            .filter(|file| !file.target)
            .map(|file| file.path.clone())
            .collect()
    }

    pub(super) fn evidence(&self) -> Vec<CheckedFile> {
        self.files
            .iter()
            .map(|source| CheckedFile {
                path: source.path.clone(),
                size: source.before.as_ref().map_or(0, Vec::len),
                before: digest(source.before.as_deref()),
                after: None,
                target: source.target,
            })
            .collect()
    }

    pub(super) fn before(&self) -> Images<'_> {
        self.files
            .iter()
            .filter_map(|f| f.before.as_deref().map(|b| (f.path.as_str(), b)))
            .collect()
    }

    fn verify_source(
        &self,
        root: &Path,
        rel: &str,
        path: &Path,
        snapshot: &DiskSnapshot,
    ) -> Result<(), String> {
        let source = self
            .files
            .iter()
            .find(|f| f.target && f.path == rel)
            .ok_or_else(|| format!("Unbound edit target: {rel}"))?;
        if entry_path_key(path) != entry_path_key(&root.join(rel))
            || matches!(snapshot, DiskSnapshot::Symlink { .. })
            || (!snapshot.is_vacated_in_batch() && snapshot.bytes() != source.before.as_deref())
        {
            return Err(format!("Preverification planning input changed: {rel}"));
        }
        Ok(())
    }

    pub(super) fn candidate<'a>(
        &'a self,
        root: &Path,
        plans: &'a [PlannedWrite],
        files: &mut [CheckedFile],
    ) -> Result<Images<'a>, String> {
        for plan in plans {
            self.verify_source(root, &plan.rel_path, &plan.write_target_path, &plan.source)?;
            match &plan.op {
                PlanOp::CaseOnlyRename { .. } => {
                    return Err("Case-only rename is ambiguous in a private copy.".into());
                }
                PlanOp::MoveRename(dest) => {
                    self.verify_source(root, &dest.rel_path, &dest.target_path, &dest.snapshot)?
                }
                _ => {}
            }
        }
        let mut after = Vec::new();
        let mut evidence = Vec::with_capacity(files.len());
        let mut total = 0;
        if files.len() != self.files.len() {
            return Err("Missing preverification input evidence.".into());
        }
        for (source, file) in self.files.iter().zip(files.iter()) {
            let path = source.path.as_str();
            let before = source.before.as_deref();
            let write = plans.iter().find(|p| {
                !p.is_delete() && !p.is_no_op && p.rename_rel_path().unwrap_or(&p.rel_path) == path
            });
            let image = if let Some(plan) = write {
                Some(plan.new_bytes.as_slice())
            } else if plans
                .iter()
                .any(|p| p.rel_path == path && p.vacates_source())
            {
                None
            } else {
                before
            };
            let size = before.map_or(0, <[u8]>::len) + image.map_or(0, <[u8]>::len);
            total += size;
            if total > BYTE_LIMIT {
                return Err("Planned candidate images exceed 16 MiB.".into());
            }
            if let Some(data) = image {
                // The publication check reads under the same cap as the preview.
                if data.len() as u64 > agyrs_core::workspace::repo::MAX_INDEXED_FILE_BYTES {
                    return Err(format!("Preverification output exceeds 8 MiB: {path}"));
                }
                after.push((path, data));
            }
            let hash = if image == before {
                file.before.clone()
            } else {
                digest(image)
            };
            evidence.push((size, hash));
        }
        if files
            .iter()
            .zip(&evidence)
            .all(|(f, (_, h))| f.before == *h)
        {
            return Err("Preverification requires a nonempty change.".into());
        }
        // A rejected image set must leave the baseline evidence intact.
        for (file, (size, hash)) in files.iter_mut().zip(evidence) {
            file.size = size;
            file.after = Some(hash);
        }
        Ok(after)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Expected {
    Original,
    Published,
    // A partial rollback may leave either known version. Report third-party versions only.
    Either,
}

pub(super) fn check_inputs(
    root: &Path,
    files: &[CheckedFile],
    expected: Expected,
    changed: &mut Vec<String>,
    cancel: Option<&CancellationToken>,
) -> Result<(), String> {
    for file in files {
        check_cancelled(cancel)?;
        if !input::read(root, &file.path, file.target).is_ok_and(|bytes| {
            let hash = digest(bytes.as_deref());
            match expected {
                Expected::Original => hash == file.before,
                Expected::Published => file.after.as_ref() == Some(&hash),
                Expected::Either => hash == file.before || file.after.as_ref() == Some(&hash),
            }
        }) {
            changed.push(file.path.clone());
        }
    }
    if !changed.is_empty() {
        return Err(format!(
            "Inputs changed or unavailable: {}. Preverify again.",
            changed.join(", ")
        ));
    }
    Ok(())
}

pub(super) fn check_node(root: &Path, tool: &str) -> Result<runner::NodePin, String> {
    let pin = runner::pin_node(root)?;
    if pin.tool() != tool {
        return Err("Node changed. Preverify again.".into());
    }
    Ok(pin)
}

use super::{Change, Image, Record, digest};
use crate::commit::fs_ops::normalize_path_key;
use crate::types::{CasMetadata, PlanKind, PlannedWrite};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct Capture<'a> {
    pub record: Record,
    pub blobs: HashMap<String, &'a [u8]>,
}

impl<'a> Capture<'a> {
    fn image(
        &mut self,
        bytes: Option<&'a [u8]>,
        link: Option<&Path>,
        meta: Option<&CasMetadata>,
    ) -> io::Result<Image> {
        if let Some(link) = link {
            return Ok(Image::Link(link.to_owned()));
        }
        let Some(bytes) = bytes else {
            return Ok(Image::Absent);
        };
        let hash = digest(bytes)?;
        self.blobs.entry(hash.clone()).or_insert(bytes);
        let _ = meta;
        Ok(Image::File { hash, mode: None })
    }

    pub fn from_plans(
        id: u64,
        root: PathBuf,
        plans: &'a [PlannedWrite],
        created_dirs: &[PathBuf],
        removed_dirs: &[PathBuf],
    ) -> io::Result<Self> {
        let mut batch = Capture::default();
        batch.record.id = id;
        batch.record.root = root;
        batch.record.time_ms = super::now_ms();
        let mut paths = BTreeMap::new();
        // Capture occupied sources first, including rename cycles and delete + recreate.
        for p in plans.iter().filter(|p| !p.is_no_op && p.existed) {
            let img = batch.image(
                p.original_bytes.as_deref(),
                p.original_symlink_target.as_deref(),
                p.original_meta.as_ref(),
            )?;
            paths.insert(
                normalize_path_key(&p.write_target_path),
                Change::new(&p.write_target_path, img),
            );
        }
        for p in plans.iter().filter(|p| !p.is_no_op) {
            let src = &p.write_target_path;
            paths
                .entry(normalize_path_key(src))
                .or_insert_with(|| Change::new(src, Image::Absent));
            if let Some(dest) = &p.rename_target_path {
                let original = p.dest_original_path.as_deref().unwrap_or(dest);
                let img = batch.image(
                    p.dest_original_bytes.as_deref(),
                    p.dest_original_symlink_target.as_deref(),
                    p.dest_original_meta.as_ref(),
                )?;
                paths
                    .entry(normalize_path_key(dest))
                    .or_insert_with(|| Change::new(original, img));
            }
        }
        // Populate in-memory `after` images after all `before` states are recorded (deleted sources stay `Image::Absent`).
        for p in plans
            .iter()
            .filter(|p| !p.is_no_op && p.kind != PlanKind::Delete)
        {
            let dest = p
                .rename_target_path
                .as_ref()
                .unwrap_or(&p.write_target_path);
            let link = p.restore_link.as_deref().or_else(|| {
                (p.kind == PlanKind::Rename)
                    .then_some(p.original_symlink_target.as_deref())
                    .flatten()
            });
            let new = batch.image(Some(&p.new_bytes), link, p.original_meta.as_ref())?;
            let change = paths
                .get_mut(&normalize_path_key(dest))
                .expect("destination registered");
            change.after_path = dest.clone();
            change.after = new;
        }
        for dir in created_dirs {
            let change = paths
                .entry(normalize_path_key(dir))
                .or_insert_with(|| Change::new(dir, Image::Absent));
            change.after = Image::Directory;
        }
        for dir in removed_dirs {
            let change = paths
                .entry(normalize_path_key(dir))
                .or_insert_with(|| Change::new(dir, Image::Directory));
            change.before = Image::Directory;
        }
        batch.record.changes = paths.into_values().collect();
        Ok(batch)
    }
}

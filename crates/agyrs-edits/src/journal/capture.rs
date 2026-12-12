use super::{Change, Image, Record, digest};
use crate::commit::fs_ops::normalize_path_key;
use crate::types::{DiskSnapshot, PlanOp, PlannedWrite};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct Capture<'a> {
    pub record: Record,
    pub blobs: HashMap<String, &'a [u8]>,
}

impl<'a> Capture<'a> {
    fn image(&mut self, bytes: Option<&'a [u8]>, link: Option<&Path>) -> io::Result<Image> {
        if let Some(link) = link {
            return Ok(Image::Link(link.to_owned()));
        }
        let Some(bytes) = bytes else {
            return Ok(Image::Absent);
        };
        let hash = digest(bytes)?;
        self.blobs.entry(hash.clone()).or_insert(bytes);
        Ok(Image::File(hash))
    }

    fn image_from_snapshot(&mut self, snap: &'a DiskSnapshot) -> io::Result<Image> {
        match snap {
            DiskSnapshot::Symlink { target } => Ok(Image::Link(target.clone())),
            DiskSnapshot::RegularFile { bytes, .. } => {
                let hash = digest(bytes)?;
                self.blobs.entry(hash.clone()).or_insert(bytes.as_slice());
                Ok(Image::File(hash))
            }
            DiskSnapshot::Absent | DiskSnapshot::VacatedInBatch => Ok(Image::Absent),
        }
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
        for p in plans.iter().filter(|p| !p.is_no_op && p.source.existed()) {
            let img = batch.image_from_snapshot(&p.source)?;
            paths.insert(
                normalize_path_key(&p.write_target_path),
                Change::new(&p.write_target_path, img),
            );
        }
        for p in plans.iter().filter(|p| !p.is_no_op) {
            let src = &p.write_target_path;
            if p.is_rename() {
                batch
                    .record
                    .renames
                    .push((src.clone(), p.effective_path().to_owned()));
            }
            paths
                .entry(normalize_path_key(src))
                .or_insert_with(|| Change::new(src, Image::Absent));
            match &p.op {
                PlanOp::MoveRename(dest) => {
                    let original = dest.restore_path();
                    let img = batch.image_from_snapshot(&dest.snapshot)?;
                    paths
                        .entry(normalize_path_key(&dest.target_path))
                        .or_insert_with(|| Change::new(original, img));
                }
                PlanOp::CaseOnlyRename { target_path, .. } => {
                    paths
                        .entry(normalize_path_key(target_path))
                        .or_insert_with(|| Change::new(target_path, Image::Absent));
                }
                PlanOp::Write { .. } | PlanOp::Delete => {}
            }
        }
        // Populate in-memory `after` images after all `before` states are recorded (deleted sources stay `Image::Absent`).
        for p in plans.iter().filter(|p| !p.is_no_op && !p.is_delete()) {
            let dest = p.effective_path();
            let link = p.restore_link.as_deref().or_else(|| {
                (p.is_rename() && !p.replace_symlink_entry && p.hunk_count == 0)
                    .then_some(p.source.symlink_target())
                    .flatten()
            });
            let new = batch.image(Some(&p.new_bytes), link)?;
            let change = paths
                .get_mut(&normalize_path_key(dest))
                .expect("destination registered");
            change.after_path = dest.to_path_buf();
            change.after = new;
        }
        for dir in created_dirs {
            let change = paths
                .entry(normalize_path_key(dir))
                .or_insert_with(|| Change::new(dir, Image::Absent));
            change.after_path = dir.clone();
            change.after = Image::Directory;
        }
        for dir in removed_dirs {
            let change = paths
                .entry(normalize_path_key(dir))
                .or_insert_with(|| Change::new(dir, Image::Directory));
            change.before_path = dir.clone();
            change.before = Image::Directory;
        }
        batch.record.changes = paths.into_values().collect();
        Ok(batch)
    }
}

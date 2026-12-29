//! Short-lived, owner-only input trees. A fresh directory belongs to exactly one run.

use crate::commit::fs_ops::retry_windows_sharing;
use agyrs_core::paths::{
    is_safe_private_storage_dir, is_windows_reserved_device_path, resolve_plugin_data_dir,
};
use agyrs_win32::win32::{self, SnapshotDirectory};
use std::collections::{BTreeMap, hash_map::RandomState};
use std::fs::{self, File};
use std::hash::BuildHasher;
use std::io::{self, Read, Seek, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::SystemTime;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const MAX_DEPTH: usize = 128;

pub(super) struct Scratch {
    root: PathBuf,
    files: BTreeMap<PathBuf, File>,
    directories: BTreeMap<PathBuf, File>,
    private: SnapshotDirectory,
    _ancestors: Vec<File>,
}

impl Scratch {
    pub(super) fn new(roots: &[PathBuf]) -> Result<Self, String> {
        let data = resolve_plugin_data_dir().ok_or("private plugin data unavailable")?;
        Self::create(&data, roots).map_err(|e| format!("cannot create private preverify copy: {e}"))
    }

    fn create(data: &Path, roots: &[PathBuf]) -> io::Result<Self> {
        let store = data.join("preverify");
        if roots.is_empty()
            || !data.is_absolute()
            || !matches!(data.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
            || roots.iter().any(|r| {
                !r.is_absolute()
                    || !is_safe_private_storage_dir(data, r)
                    || !is_safe_private_storage_dir(&store, r)
            })
        {
            return Err(io::Error::other(
                "need local private storage outside all workspace roots",
            ));
        }
        // Pin each ancestor before resolving the next. Never create through a junction.
        let mut ancestors = Vec::new();
        for dir in data.ancestors().collect::<Vec<_>>().into_iter().rev() {
            let pin = match win32::pin_directory(dir) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(dir) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                    _ => win32::pin_directory(dir)?,
                },
                result => result?,
            };
            ancestors.push(pin);
        }
        // The protected, owner-only DACL is inherited by every fresh run directory.
        let private = win32::ensure_snapshot_dir(&store, true)?;
        for _ in 0..8 {
            let salt = RandomState::new().hash_one((std::process::id(), SystemTime::now()));
            let root = store.join(format!("run-{salt:016x}"));
            match fs::create_dir(&root) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
                Ok(()) => {}
            }
            let handle = retry_windows_sharing(|| open_directory(&root)).map_err(|e| {
                io::Error::other(format!("cannot pin new directory for cleanup: {e}"))
            })?;
            let directories = BTreeMap::from([(root.clone(), handle)]);
            return Ok(Self {
                root,
                files: BTreeMap::new(),
                directories,
                private,
                _ancestors: ancestors,
            });
        }
        Err(io::Error::other("cannot reserve a fresh private directory"))
    }

    pub(super) fn path(&self) -> &Path {
        &self.root
    }

    pub(super) fn seed<'a>(
        &mut self,
        files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> Result<(), String> {
        let files: Vec<_> = files.into_iter().collect();
        for &(name, bytes) in &files {
            self.copy_input(name, bytes)
                .map_err(|e| format!("cannot stage preverify input: {e}"))?;
        }
        self.check(files)
    }

    fn copy_input(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        super::input::validate_path(name).map_err(io::Error::other)?;
        let mut path = self.root.clone();
        let mut parts = name.split('/').peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            if parts.peek().is_none() {
                break;
            }
            if !self.directories.contains_key(&path) {
                fs::create_dir(&path)?;
                self.directories
                    .insert(path.clone(), open_directory(&path)?);
            }
        }
        // CREATE_NEW, explicit owner and FILE_SHARE_READ only. Keep this handle
        // through execution so neither replacement nor in-place writes are shared.
        let mut file = self.private.create_scratch_file(&path)?;
        file.write_all(bytes)?;
        self.files.insert(path, file);
        Ok(())
    }

    pub(super) fn check<'a>(
        &self,
        files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> Result<(), String> {
        self.verify(files)
            .map_err(|e| format!("private preverify copy changed: {e}"))
    }

    fn verify<'a>(&self, files: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> io::Result<()> {
        let mut pending = self.files.iter().collect::<BTreeMap<_, _>>();
        let mut buffer = [0; 8192];
        for (name, bytes) in files {
            let path = self.root.join(name);
            let mut file = pending.remove(&path).ok_or_else(changed)?;
            win32::check_plain_file(file)?;
            if file.metadata()?.len() != bytes.len() as u64 {
                return Err(changed());
            }
            check_identity(&path, file)?;
            file.rewind()?;
            for chunk in bytes.chunks(buffer.len()) {
                let part = &mut buffer[..chunk.len()];
                file.read_exact(part)?;
                if part != chunk {
                    return Err(changed());
                }
            }
        }
        if !pending.is_empty() {
            return Err(changed());
        }
        // Enumerate every pinned directory, including ignored names and empty directories.
        let mut entries = 0;
        for (dir, pin) in &self.directories {
            check_identity(dir, pin)?;
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if !self.files.contains_key(&path) && !self.directories.contains_key(&path) {
                    return Err(io::Error::other("unexpected file or directory"));
                }
                entries += 1;
            }
        }
        if entries + 1 != self.files.len() + self.directories.len() {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) fn close(mut self) -> Result<(), String> {
        self.cleanup()
            .map_err(|e| format!("private preverify cleanup failed: {e}"))
    }

    fn cleanup(&mut self) -> io::Result<()> {
        let Some(root) = self.directories.remove(&self.root) else {
            return Ok(());
        };
        self.files.clear();
        self.directories.clear();
        // Hold the original root with DELETE access through the final unlink.
        // A single sharing retry budget covers the entire tree, including cancellation.
        let mut remaining = 65_536;
        retry_windows_sharing(|| discard(&self.root, &root, 0, &mut remaining))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = self.cleanup() {
            let _ = writeln!(io::stderr(), "private preverify cleanup failed: {e}");
        }
    }
}

fn changed() -> io::Error {
    io::Error::other("input identity or content changed")
}

fn check_identity(path: &Path, pin: &File) -> io::Result<()> {
    let identity = win32::file_identity_and_links(path, false)?;
    let [volume, index, _] = win32::file_change_stamp(pin).ok_or_else(changed)?;
    if u64::from(identity.volume_serial) != volume
        || identity.file_index != index
        || pin.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(changed());
    }
    Ok(())
}

fn open_for_discard(path: &Path) -> io::Result<File> {
    const DELETE: u32 = 0x10000;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    File::options()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(1) // FILE_SHARE_READ
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

fn open_directory(path: &Path) -> io::Result<File> {
    let pin = open_for_discard(path)?;
    let meta = pin.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("invalid private directory"));
    }
    Ok(pin)
}

fn discard(path: &Path, pin: &File, depth: usize, remaining: &mut usize) -> io::Result<()> {
    let meta = pin.metadata()?;
    // Never follow an injected directory link, even on a failed or cancelled run.
    if meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        if depth >= MAX_DEPTH {
            return Err(io::Error::other("private copy too deep"));
        }
        for entry in fs::read_dir(path)? {
            *remaining = remaining
                .checked_sub(1)
                .ok_or_else(|| io::Error::other("private copy entry limit exceeded"))?;
            let entry = entry?;
            // Win32 may otherwise reinterpret a noncanonical leaf during a path-based open.
            if entry.file_name().to_str().is_none_or(|s| {
                s.ends_with(['.', ' '])
                    || s.contains(['/', '\\', ':'])
                    || is_windows_reserved_device_path(s)
            }) {
                return Err(io::Error::other("invalid private copy entry"));
            }
            let child = entry.path();
            discard(&child, &open_for_discard(&child)?, depth + 1, remaining)?;
        }
    }
    win32::mark_file_for_deletion(pin)
}

#[cfg(test)]
#[path = "scratch_tests.rs"]
mod tests;

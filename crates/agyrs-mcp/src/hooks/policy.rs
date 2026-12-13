use super::{ensure_state_dir, write_json_atomic};
use crate::ipc::{now_unix_ms, owned_process_alive_hook};
use agyrs_core::paths::short_path_hash;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Deserialize, Serialize)]
struct Owner {
    pid: u32,
    created_ms: u64,
    creation_100ns: Option<u64>,
    dirs: Vec<PathBuf>,
}

impl Owner {
    fn is_live(&self) -> bool {
        owned_process_alive_hook()
            .is_none_or(|alive| alive(self.pid, self.created_ms, self.creation_100ns))
    }
}

#[derive(Deserialize, Serialize)]
struct Policy {
    // Publication order also records the last configuration between host sessions.
    owners: Vec<Owner>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredPolicy {
    Current(Policy),
    Legacy(Vec<PathBuf>),
}

fn load(path: &Path) -> io::Result<StoredPolicy> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return Err(io::Error::other("invalid hook policy file"));
    }
    serde_json::from_slice(&fs::read(path)?).map_err(io::Error::other)
}

/// Publish the resident MCP's effective policy without replacing another live owner's limits.
pub fn publish_hook_policy(
    state_dir: &Path,
    ws_hash: &str,
    dirs: Vec<PathBuf>,
    creation_100ns: Option<u64>,
) -> io::Result<()> {
    let path = state_dir.join(format!("policy-{ws_hash}.json"));
    ensure_state_dir(state_dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir.join("policy.lock"))?;
    lock.lock()?;
    let mut owners = match load(&path) {
        Ok(StoredPolicy::Current(policy)) => policy.owners,
        Ok(StoredPolicy::Legacy(_)) => Vec::new(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(err),
    };
    let pid = std::process::id();
    owners.retain(|owner| owner.pid != pid && owner.is_live());
    owners.push(Owner {
        pid,
        created_ms: now_unix_ms(),
        creation_100ns,
        dirs,
    });
    write_json_atomic(&path, &Policy { owners })
}

pub(super) fn read_extra_read_only_dirs(
    state_dir: &Path,
    roots: &[&Path],
) -> io::Result<Vec<PathBuf>> {
    // Use the same stable lock as publishers. Opening an old policy while it is
    // being replaced can fail with a sharing violation on Windows.
    let _reader = match OpenOptions::new()
        .read(true)
        .open(state_dir.join("policy.lock"))
    {
        Ok(file) => {
            file.lock_shared()?;
            Some(file)
        }
        // Older installations may have only a policy JSON file.
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let mut dirs = Vec::new();
    for root in roots {
        let path = state_dir.join(format!("policy-{}.json", short_path_hash(root)));
        match load(&path) {
            Ok(StoredPolicy::Legacy(legacy)) => dirs.extend(legacy),
            Ok(StoredPolicy::Current(policy)) => {
                let mut live = policy
                    .owners
                    .iter()
                    .filter(|owner| owner.is_live())
                    .peekable();
                if live.peek().is_some() {
                    for owner in live {
                        dirs.extend_from_slice(&owner.dirs);
                    }
                } else if let Some(last) = policy.owners.last() {
                    dirs.extend_from_slice(&last.dirs);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    dirs.sort_unstable();
    dirs.dedup();
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_readers_observe_a_complete_policy_during_publication() {
        let state =
            std::env::temp_dir().join(format!("agyrs-policy-publication-{}", std::process::id()));
        let key = short_path_hash(&state);
        let publish =
            |name: &str| publish_hook_policy(&state, &key, vec![state.join(name)], None).unwrap();
        publish("before");
        std::thread::scope(|threads| {
            for _ in 0..3 {
                threads.spawn(|| {
                    for _ in 0..32 {
                        let dirs = read_extra_read_only_dirs(&state, &[&state]).unwrap();
                        assert!(dirs == [state.join("before")] || dirs == [state.join("after")]);
                    }
                });
            }
            for _ in 0..16 {
                publish("after");
            }
        });
        fs::remove_file(state.join(format!("policy-{key}.json"))).unwrap();
        fs::remove_file(state.join("policy.lock")).unwrap();
        fs::remove_dir(state).unwrap();
    }
}

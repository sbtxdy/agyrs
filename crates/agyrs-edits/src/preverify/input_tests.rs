use super::*;
use crate::commit::fs_ops::{create_dir_alias, remove_dir_alias};
use crate::tests::TestDir;
use std::fs;

#[test]
fn preverify_requires_the_git_root_and_rejects_pointer_files() {
    let tmp = TestDir::new("pv-workspace");
    let root = tmp.path();
    let sub = root.join("sub");
    fs::create_dir(root.join(".git")).expect("git directory");
    fs::create_dir(&sub).expect("subdirectory");
    fs::write(root.join(".gitignore"), "sub/hidden.txt\n").expect("parent rule");
    check_workspace(root).expect("git root");
    assert!(read(root, "sub/hidden.txt", true).is_err());
    assert!(
        check_workspace(&sub)
            .expect_err("subdirectory")
            .contains("Git workspace root")
    );

    fs::write(sub.join(".git"), "gitdir: ../missing\n").expect("pointer");
    assert!(
        check_workspace(&sub)
            .expect_err("pointer cwd")
            .contains(".git file")
    );
    assert!(
        read(root, "sub/other.txt", true)
            .expect_err("nested pointer")
            .contains(".git file")
    );

    let nested = sub.join("nested");
    fs::create_dir_all(nested.join(".git")).expect("independent repository");
    check_workspace(&nested).expect("do not consult a parent outside the nearest git root");
}

#[test]
fn preverify_accepts_only_exact_workspace_paths() {
    for path in [
        "src/empty",
        "src/a.mjs",
        "目录/说明.txt",
        "name with spaces.rs",
    ] {
        validate_path(path).expect("valid input path");
    }
    for path in [
        "",
        "/src",
        "src/",
        "src//a",
        "./a",
        "a/../b",
        r"src\a",
        "c:/a",
        "a:stream",
        "a./b",
        "a /b",
        "nul.txt",
        "con .txt",
        "Lpt¹.txt",
        "COM0",
        "prn/file",
        "x*x",
        "a\nb",
        ".git/config",
        ".env",
        "keys/prod.txt",
        "my-api-key.json",
        "a.agy-bak.txt",
    ] {
        assert!(validate_path(path).is_err(), "{path:?}");
    }
}

#[test]
fn preverify_checks_ancestral_ignores_including_absent_targets() {
    let tmp = TestDir::new("pv-ignore");
    let root = tmp.path();
    fs::create_dir_all(root.join(".git/info")).expect("git info");
    fs::write(root.join(".git/info/exclude"), "local.txt\n").expect("git exclude");
    fs::create_dir(root.join("src")).expect("directory");
    fs::write(root.join(".gitignore"), "*.tmp\nblocked/\n").expect("root ignore");
    fs::write(root.join("src/.ignore"), "!ok.tmp\n").expect("override");
    fs::write(root.join("src/.antigravityignore"), "inner/\n").expect("nested ignore");
    for path in [
        "src/blocked/a",
        "src/inner/b",
        "src/missing/x.tmp",
        "local.txt",
        "target/a",
        "vendor/a",
    ] {
        assert!(read(root, path, true).is_err(), "{path}");
    }
    fs::write(root.join(".ignore"), "!vendor/\n").expect("directory override");
    for path in ["src/ok.tmp", "new/sub/file.txt", "vendor/code.rs"] {
        assert_eq!(read(root, path, true).expect("absent"), None);
    }
    assert!(!root.join("new").exists());
    fs::write(root.join("src/.ignore"), [0xff]).expect("invalid rule bytes");
    assert!(read(root, "src/new.txt", true).is_err());
}

#[test]
fn preverify_pins_dependency_bytes_and_parent_during_publish() {
    let tmp = TestDir::new("pv-pin");
    let root = tmp.path();
    let dir = root.join("source");
    fs::create_dir(&dir).expect("directory");
    let path = dir.join("data.txt");
    let bytes = b"\xef\xbb\xbfdata\r\n";
    fs::write(&path, bytes).expect("dependency");
    let pin = pin_dependency(root, "source/data.txt").expect("pin dependency");
    assert_eq!(
        read(root, "source/data.txt", false)
            .expect("read")
            .as_deref(),
        Some(bytes.as_slice())
    );
    assert!(fs::write(&path, b"new").is_err());
    assert!(fs::rename(&dir, root.join("moved")).is_err());
    drop(pin);
    fs::write(&path, b"new").expect("released after publish");
    let writable = fs::metadata(&path).expect("metadata").permissions();
    let mut readonly = writable.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&path, readonly).expect("mark read-only");
    let target = read(root, "source/data.txt", true);
    let dependency = read(root, "source/data.txt", false);
    fs::set_permissions(&path, writable).expect("restore permissions");
    assert!(target.is_err());
    assert_eq!(dependency.expect("still readable"), Some(b"new".to_vec()));
    assert!(read(root, "Source/data.txt", false).is_err());
    assert!(read(root, "source/Data.txt", false).is_err());
    File::options()
        .write(true)
        .open(&path)
        .expect("open")
        .set_len(MAX_INDEXED_FILE_BYTES + 1)
        .expect("oversized");
    assert!(read(root, "source/data.txt", false).is_err());
}

#[test]
fn preverify_rejects_linked_inputs_and_extra_streams() {
    let tmp = TestDir::new("pv-links");
    let root = tmp.path();
    let dir = root.join("src");
    let alias = root.join("alias");
    fs::create_dir(&dir).expect("directory");
    fs::write(dir.join("file.txt"), b"data").expect("data");
    create_dir_alias(&dir, &alias);
    let linked = read(root, "alias/file.txt", false);
    remove_dir_alias(&alias);
    assert!(linked.is_err());
    fs::hard_link(dir.join("file.txt"), root.join("other.txt")).expect("hard link");
    assert!(read(root, "other.txt", false).is_err());
    assert!(read(root, "src/file.txt", true).is_err());
    fs::write(root.join("plain.txt"), b"").expect("empty file");
    assert_eq!(
        read(root, "plain.txt", true).expect("empty"),
        Some(Vec::new())
    );
    fs::write(root.join("plain.txt:meta"), b"keep").expect("named stream");
    let reason = read(root, "plain.txt", true).expect_err("ADS");
    assert!(reason.contains("alternate data streams"), "{reason}");
    assert_eq!(fs::read(root.join("plain.txt:meta")).expect("ADS"), b"keep");
}

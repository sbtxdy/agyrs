use super::*;
use crate::tests::{TestDir, require_symlink_or_skip};
use std::os::windows::fs::{FileExt, symlink_dir};

fn create(base: &TestDir) -> Scratch {
    let root = base.path().join("workspace");
    fs::create_dir_all(&root).expect("workspace");
    Scratch::create(&base.path().join("private/data"), &[root]).expect("private scratch")
}

#[test]
fn session_isolation_pinned_bytes_exact_tree_and_cleanup() {
    let base = TestDir::new("preverify-scratch");
    let mut before = create(&base);
    let mut after = create(&base);
    let original = before.path().to_owned();
    let candidate = after.path().to_owned();
    assert_ne!(original, candidate);
    let large = vec![0x8a; 8193];
    let files = [
        ("src/a.mjs", large.as_slice()),
        ("src/empty", b"".as_slice()),
    ];
    before.seed(files).expect("baseline");
    after
        .seed([("src/a.mjs", b"after".as_slice())])
        .expect("candidate");
    let path = original.join("src/a.mjs");
    assert_eq!(fs::read(&path).expect("shared read"), large);
    assert!(fs::write(&path, b"changed").is_err());
    assert!(fs::rename(&original, base.path().join("moved")).is_err());
    assert!(before.check([files[0]]).is_err());
    let extra = original.join("src/.ignored");
    fs::create_dir(&extra).expect("extra directory");
    assert!(before.check(files).is_err());
    fs::remove_dir(extra).expect("remove extra directory");
    before.check(files).expect("unchanged");
    // Simulate a same-length content change through the only permitted writer.
    before.files[&path]
        .seek_write(&[1], 8192)
        .expect("alter last byte");
    assert!(before.check(files).is_err());
    before.close().expect("explicit cleanup");
    assert!(!original.exists());
    assert_eq!(
        fs::read(candidate.join("src/a.mjs")).expect("candidate"),
        b"after"
    );
    drop(after);
    assert!(!candidate.exists());
}

#[test]
fn last_handle_releases_staged_bytes_even_without_directory_cleanup() {
    let base = TestDir::new("preverify-close");
    let mut scratch = create(&base);
    scratch
        .seed([("src/main.mjs", b"private".as_slice())])
        .unwrap();
    let path = scratch.path().join("src/main.mjs");
    let reader = File::open(&path).expect("shared reader");
    drop(scratch.files.remove(&path).expect("writer"));
    drop(reader);
    assert_eq!(
        fs::metadata(&path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert!(scratch.path().is_dir());
    scratch.close().expect("cleanup empty directories");
}

#[test]
fn rejects_workspace_overlap_unsafe_components_and_inherited_store() {
    let base = TestDir::new("preverify-invalid");
    let first = base.path().join("first");
    let second = base.path().join("second");
    fs::create_dir(&first).expect("first workspace");
    fs::create_dir(&second).expect("second workspace");
    let nested = second.join("missing/data");
    assert!(Scratch::create(&nested, &[first, second.clone()]).is_err());
    assert!(!second.join("missing").exists());
    let public = base.path().join("public");
    fs::create_dir_all(public.join("preverify")).expect("inherited ACL");
    assert!(Scratch::create(&public, &[second]).is_err());

    let mut scratch = create(&base);
    for bad in [
        "../escape",
        "a/../../escape",
        "C:escape",
        "file:stream",
        "dir./x",
        "./x",
        "/absolute",
        "src//file",
        "nul.txt",
        r"src\file",
    ] {
        assert!(scratch.seed([(bad, b"bad".as_slice())]).is_err(), "{bad}");
    }
    scratch.check([]).expect("no partial writes");
}

#[test]
fn extra_hardlink_and_directory_link_cannot_escape_cleanup() {
    let base = TestDir::new("preverify-links");
    let external = base.path().join("external");
    fs::create_dir(&external).expect("external directory");
    let outside = external.join("keep");
    fs::write(&outside, b"untouched").expect("external file");
    let scratch = create(&base);
    // A direct CreateHardLink opens the pinned parent for write on NTFS.
    // Use an unexpected child directory to exercise actual recursive cleanup.
    let injected = scratch.path().join("unexpected");
    fs::create_dir(&injected).expect("injected directory");
    fs::hard_link(&outside, injected.join("extra")).expect("injected hardlink");
    assert!(scratch.check([]).is_err());
    if let Err(e) = symlink_dir(&external, injected.join("link")) {
        require_symlink_or_skip("scratch directory link", &e);
    } else {
        let alias = base.path().join("plugin-alias");
        symlink_dir(&external, &alias).expect("plugin data alias");
        let workspace = base.path().join("workspace");
        assert!(Scratch::create(&alias.join("new"), &[workspace]).is_err());
        assert!(!external.join("new").exists());
    }
    scratch.close().expect("unlink only the private entries");
    assert_eq!(fs::read(outside).expect("external file"), b"untouched");
}

#[test]
fn alternate_stream_added_during_execution_invalidates_the_copy() {
    let base = TestDir::new("preverify-stream");
    let mut scratch = create(&base);
    let files = [("main.mjs", b"original".as_slice())];
    scratch.seed(files).expect("stage input");
    // Windows shares file streams independently. A pinned default stream is insufficient.
    fs::write(scratch.path().join("main.mjs:injected"), b"extra").expect("alternate stream");
    assert!(scratch.check(files).is_err());
    scratch.close().expect("cleanup includes all streams");
}

#[test]
fn explicit_cleanup_reports_a_sharing_denial() {
    let base = TestDir::new("preverify-cleanup");
    let scratch = create(&base);
    let path = scratch.path().join("locked");
    let lock = File::options()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&path)
        .expect("exclusive handle");
    assert!(
        scratch
            .close()
            .expect_err("cleanup must fail")
            .contains("cleanup failed")
    );
    drop(lock);
    assert!(path.exists());
}

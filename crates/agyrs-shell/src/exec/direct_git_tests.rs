use super::*;
use uuid::Uuid;

// Synthetic, non-runnable fixtures. No machine Git installation or PATH edits.
fn git_bytes(wrapper: bool, version: &str) -> Vec<u8> {
    let mut bytes = b"MZ".to_vec();
    if wrapper {
        bytes.extend(wide("UCRT64\0MSYSTEM\0PLINK_PROTOCOL\0"));
    } else {
        bytes.resize(PROBE_BYTES as usize, 0);
    }
    let mut resource = vec![0; 6];
    resource.extend(wide("VS_VERSION_INFO\0Git for Windows\0ProductVersion\0"));
    resource.extend(wide(version));
    let len = resource.len() as u16;
    resource[..2].copy_from_slice(&len.to_le_bytes());
    bytes.extend(resource);
    bytes
}

impl DirectGit {
    pub(crate) fn test_install() -> PathBuf {
        let base = agyrs_core::paths::strip_windows_verbatim(
            fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir"),
        );
        let root = base.join(format!("agyrs Git-{}", Uuid::new_v4()));
        for dir in ["cmd", "bin", "etc", r"usr\bin", r"ucrt64\bin"] {
            fs::create_dir_all(root.join(dir)).expect("Git installation directory");
        }
        for dir in ["cmd", "bin"] {
            fs::write(
                root.join(dir).join("git.exe"),
                git_bytes(true, "2.56.1.windows.2"),
            )
            .expect("Git launcher");
        }
        fs::write(root.join(r"usr\bin\sh.exe"), b"sh").expect("shell");
        fs::write(
            root.join(r"ucrt64\bin\git.exe"),
            git_bytes(false, "2.56.1.windows.2"),
        )
        .expect("Git executable");
        root
    }
}

#[test]
fn direct_git_requires_matching_local_images_and_the_standard_wrapper_environment() {
    let root = DirectGit::test_install();
    let wrapper = root.join(r"cmd\git.exe");
    let exe = root.join(r"ucrt64\bin\git.exe");
    let env = vec![
        ("Path".into(), root.join("cmd").display().to_string()),
        ("HOME".into(), r"C:\Users\Person".into()),
        ("Plink_Protocol".into(), "custom".into()),
    ];
    let mut custom = env.clone();
    let git =
        DirectGit::resolve(&root.join(r"bin\git.exe"), &mut custom, &[]).expect("bin launcher");
    assert_eq!(git.executable, exe);
    assert_eq!(git.target, fs::canonicalize(&exe).expect("Git target"));
    assert_eq!(env_value(&custom, "PLINK_PROTOCOL"), Some("custom"));
    for (key, value) in [
        ("MSYSTEM", "MINGW64"),
        ("HOME", ""),
        ("HOME", r"\\server\profile"),
        ("GIT_EXEC_PATH", r"C:\custom"),
        ("MSYS", "custom"),
    ] {
        let mut changed = env.clone();
        changed.push((key.into(), value.into()));
        let original = changed.clone();
        assert!(
            DirectGit::resolve(&wrapper, &mut changed, &[]).is_none(),
            "{key}"
        );
        assert_eq!(changed, original);
    }
    let mut unchanged = env.clone();
    let config = root.join(r"etc\git-bash.config");
    fs::write(&config, "MSYS=custom").expect("config");
    assert!(DirectGit::resolve(&wrapper, &mut unchanged, &[]).is_none());
    fs::remove_file(config).expect("remove config");
    for image in [
        git_bytes(false, "2.56.0.windows.1"),
        vec![0; 120_000],
        Vec::new(),
    ] {
        fs::write(&exe, image).expect("replace target");
        assert!(DirectGit::resolve(&wrapper, &mut unchanged, &[]).is_none());
    }
    fs::remove_file(&exe).expect("remove target");
    assert!(DirectGit::resolve(&wrapper, &mut unchanged, &[]).is_none());
    assert_eq!(unchanged, env);
    fs::remove_dir_all(root).expect("cleanup");
}

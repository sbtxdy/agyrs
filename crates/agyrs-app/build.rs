//! Embed Win32 `RT_VERSION` and `RT_MANIFEST` (with `longPathAware`) resources into `agyrs.exe`.

use std::path::PathBuf;

const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;
const LANG_EN_US: u16 = 0x0409;
const RES_MEMORY_FLAGS: u16 = 0x0030; // MOVEABLE | PURE

fn parse_pkg_version(pkg_ver: &str) -> (u16, u16, u16) {
    let core = pkg_ver.split(['-', '+']).next().unwrap_or("0.0.0");
    let mut parts = core.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (major, minor, patch)
}

fn patch_manifest_version(manifest_xml: &str, version_4part: &str) -> String {
    let clean = manifest_xml.trim_start_matches('\u{FEFF}');
    let Some(tag_start) = clean.find("<assemblyIdentity") else {
        panic!("agyrs.exe.manifest is missing <assemblyIdentity>");
    };
    let Some(tag_end_rel) = clean[tag_start..].find('>') else {
        panic!("agyrs.exe.manifest has unclosed <assemblyIdentity>");
    };
    let tag_end = tag_start + tag_end_rel;
    let tag = &clean[tag_start..tag_end];
    let Some(attr_rel) = tag.find("version=\"") else {
        panic!("agyrs.exe.manifest <assemblyIdentity> is missing version attribute");
    };
    let val_start = tag_start + attr_rel + "version=\"".len();
    let Some(val_end_rel) = clean[val_start..tag_end].find('"') else {
        panic!("agyrs.exe.manifest has unclosed version attribute");
    };
    let mut out = String::with_capacity(clean.len() + 16);
    out.push_str(&clean[..val_start]);
    out.push_str(version_4part);
    out.push_str(&clean[val_start + val_end_rel..]);
    out
}

fn pad_to_4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn push_utf16le_nul(buf: &mut Vec<u8>, text: &str) -> u16 {
    let mut units: usize = 0;
    for unit in text.encode_utf16() {
        buf.extend_from_slice(&unit.to_le_bytes());
        units += 1;
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    units += 1;
    u16::try_from(units).unwrap_or_else(|_| panic!("UTF-16 string exceeds u16::MAX units"))
}

fn begin_ver_node(buf: &mut Vec<u8>, value_len: u16, value_type: u16, key: &str) -> usize {
    let start = buf.len();
    buf.extend_from_slice(&0u16.to_le_bytes()); // wLength (patched at end)
    buf.extend_from_slice(&value_len.to_le_bytes());
    buf.extend_from_slice(&value_type.to_le_bytes());
    push_utf16le_nul(buf, key);
    pad_to_4(buf);
    start
}

fn end_ver_node(buf: &mut [u8], start: usize) {
    let len = u16::try_from(buf.len() - start)
        .unwrap_or_else(|_| panic!("VS_VERSIONINFO node exceeds u16::MAX bytes"));
    buf[start..start + 2].copy_from_slice(&len.to_le_bytes());
}

fn build_version_info(major: u16, minor: u16, patch: u16, pkg_ver: &str) -> Vec<u8> {
    let mut buf = Vec::with_capacity(1024);

    // Root VS_VERSIONINFO (wValueLength = 52 bytes for VS_FIXEDFILEINFO, wType = 0 binary)
    let root = begin_ver_node(&mut buf, 52, 0, "VS_VERSION_INFO");
    let ver_ms = (u32::from(major) << 16) | u32::from(minor);
    let ver_ls = u32::from(patch) << 16;
    for field in [
        0xFEEF_04BDu32, // dwSignature
        0x0001_0000u32, // dwStrucVersion
        ver_ms,         // dwFileVersionMS
        ver_ls,         // dwFileVersionLS
        ver_ms,         // dwProductVersionMS
        ver_ls,         // dwProductVersionLS
        0x0000_003Fu32, // dwFileFlagsMask
        0u32,           // dwFileFlags
        0x0004_0004u32, // dwFileOS (VOS_NT_WINDOWS32)
        0x0000_0001u32, // dwFileType (VFT_APP)
        0u32,           // dwFileSubtype
        0u32,           // dwFileDateMS
        0u32,           // dwFileDateLS
    ] {
        buf.extend_from_slice(&field.to_le_bytes());
    }
    pad_to_4(&mut buf);

    // Child 1: StringFileInfo
    let sfi = begin_ver_node(&mut buf, 0, 1, "StringFileInfo");
    let st = begin_ver_node(&mut buf, 0, 1, "040904B0");
    let entries = [
        ("CompanyName", "agyrs"),
        (
            "FileDescription",
            "agyrs - Unified Windows code and shell engine",
        ),
        ("FileVersion", pkg_ver),
        ("InternalName", "agyrs"),
        ("LegalCopyright", "MIT License"),
        ("OriginalFilename", "agyrs.exe"),
        ("ProductName", "agyrs"),
        ("ProductVersion", pkg_ver),
    ];
    for (key, val) in entries {
        pad_to_4(&mut buf);
        let val_units = u16::try_from(val.encode_utf16().count() + 1)
            .unwrap_or_else(|_| panic!("version string exceeds u16::MAX units"));
        let node = begin_ver_node(&mut buf, val_units, 1, key);
        push_utf16le_nul(&mut buf, val);
        end_ver_node(&mut buf, node);
    }
    end_ver_node(&mut buf, st);
    end_ver_node(&mut buf, sfi);

    // Align to 4-byte boundary before sibling VarFileInfo
    pad_to_4(&mut buf);

    // Child 2: VarFileInfo
    let vfi = begin_ver_node(&mut buf, 0, 1, "VarFileInfo");
    let var = begin_ver_node(&mut buf, 4, 0, "Translation");
    buf.extend_from_slice(&LANG_EN_US.to_le_bytes());
    buf.extend_from_slice(&0x04B0u16.to_le_bytes());
    end_ver_node(&mut buf, var);
    end_ver_node(&mut buf, vfi);

    end_ver_node(&mut buf, root);
    buf
}

fn write_null_res_header(out: &mut Vec<u8>) {
    out.extend_from_slice(&0u32.to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // TYPE marker
    out.extend_from_slice(&0u16.to_le_bytes()); // TYPE id
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // NAME marker
    out.extend_from_slice(&0u16.to_le_bytes()); // NAME id
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&0u16.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&0u16.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
}

fn write_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, lang: u16, data: &[u8]) {
    pad_to_4(out);
    let data_size = u32::try_from(data.len())
        .unwrap_or_else(|_| panic!("Win32 resource entry exceeds u32::MAX bytes"));
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&RES_MEMORY_FLAGS.to_le_bytes());
    out.extend_from_slice(&lang.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    pad_to_4(out);
}

fn main() {
    let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR") else {
        return;
    };
    let manifest_path = PathBuf::from(manifest_dir).join("agyrs.exe.manifest");
    println!("cargo:rerun-if-changed={}", manifest_path.display());
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    let Some(out_dir) = std::env::var_os("OUT_DIR") else {
        return;
    };
    let pkg_ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let (major, minor, patch) = parse_pkg_version(&pkg_ver);
    let version_4part = format!("{major}.{minor}.{patch}.0");

    let manifest_raw = std::fs::read_to_string(&manifest_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", manifest_path.display()));
    let manifest_patched = patch_manifest_version(&manifest_raw, &version_4part);
    let version_info = build_version_info(major, minor, patch, &pkg_ver);

    let mut res = Vec::with_capacity(2048);
    write_null_res_header(&mut res);
    write_res_entry(&mut res, RT_VERSION, 1, LANG_EN_US, &version_info);
    write_res_entry(
        &mut res,
        RT_MANIFEST,
        1,
        LANG_EN_US,
        manifest_patched.as_bytes(),
    );

    let res_path = PathBuf::from(out_dir).join("agyrs.res");
    std::fs::write(&res_path, &res)
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", res_path.display()));

    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Resolve this executable's static imports with LOAD_LIBRARY_SEARCH_SYSTEM32.
        println!("cargo:rustc-link-arg-bin=agyrs=/DEPENDENTLOADFLAG:0x800");
        println!("cargo:rustc-link-arg-bin=agyrs=/MANIFEST:NO");
        println!("cargo:rustc-link-arg-bin=agyrs={}", res_path.display());
    }
}

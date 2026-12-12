use super::*;

#[test]
fn long_path_aware_manifest_is_embedded_in_agyrs_binary() {
    let bytes = std::fs::read(BIN).expect("read agyrs.exe binary");
    let needle = b"longPathAware";
    assert!(
        bytes.windows(needle.len()).any(|w| w == needle),
        "agyrs.exe PE binary must embed <longPathAware>true</longPathAware> manifest"
    );
    let true_needle = b">true</longPathAware>";
    assert!(
        bytes.windows(true_needle.len()).any(|w| w == true_needle),
        "agyrs.exe PE manifest must set longPathAware to true"
    );
}

fn pe_u16(bytes: &[u8], offset: usize) -> u16 {
    let slice = bytes
        .get(offset..offset + 2)
        .unwrap_or_else(|| panic!("PE u16 out of bounds at {offset:#x}"));
    u16::from_le_bytes([slice[0], slice[1]])
}

fn pe_u32(bytes: &[u8], offset: usize) -> u32 {
    let slice = bytes
        .get(offset..offset + 4)
        .unwrap_or_else(|| panic!("PE u32 out of bounds at {offset:#x}"));
    u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
}

struct PeSection {
    virtual_size: u32,
    virtual_address: u32,
    size_of_raw_data: u32,
    pointer_to_raw_data: u32,
}

fn rva_to_file_offset(sections: &[PeSection], rva: u32) -> usize {
    for sec in sections {
        let span = sec.virtual_size.max(sec.size_of_raw_data);
        if rva >= sec.virtual_address && rva < sec.virtual_address.saturating_add(span) {
            let delta = rva - sec.virtual_address;
            assert!(
                delta < sec.size_of_raw_data,
                "RVA {rva:#x} falls outside raw data of section at {:#x}",
                sec.virtual_address
            );
            return (sec.pointer_to_raw_data + delta) as usize;
        }
    }
    panic!("RVA {rva:#x} did not map to any PE section");
}

fn find_rsrc_dir_entry(
    bytes: &[u8],
    rsrc_base: usize,
    dir_rel: usize,
    target_id: Option<u16>,
) -> Option<(u16, u32)> {
    let dir_off = rsrc_base + dir_rel;
    let num_named = usize::from(pe_u16(bytes, dir_off + 12));
    let num_id = usize::from(pe_u16(bytes, dir_off + 14));
    let entries_off = dir_off + 16 + num_named * 8;
    for idx in 0..num_id {
        let entry_off = entries_off + idx * 8;
        let id_field = pe_u32(bytes, entry_off);
        let offset_field = pe_u32(bytes, entry_off + 4);
        assert_eq!(id_field & 0x8000_0000, 0, "expected integer resource ID");
        let id = (id_field & 0xFFFF) as u16;
        if target_id.is_none_or(|want| want == id) {
            return Some((id, offset_field));
        }
    }
    None
}

fn extract_pe_resource(
    bytes: &[u8],
    sections: &[PeSection],
    rsrc_base: usize,
    res_type: u16,
    res_id: u16,
) -> Vec<u8> {
    let (_, type_off) = find_rsrc_dir_entry(bytes, rsrc_base, 0, Some(res_type))
        .unwrap_or_else(|| panic!("missing PE resource type {res_type}"));
    assert_ne!(
        type_off & 0x8000_0000,
        0,
        "type {res_type} must point to subdir"
    );
    let (_, id_off) = find_rsrc_dir_entry(
        bytes,
        rsrc_base,
        (type_off & 0x7FFF_FFFF) as usize,
        Some(res_id),
    )
    .unwrap_or_else(|| panic!("missing PE resource id {res_id} under type {res_type}"));
    assert_ne!(id_off & 0x8000_0000, 0, "id {res_id} must point to subdir");
    let lang_dir_rel = (id_off & 0x7FFF_FFFF) as usize;
    let (_, lang_off) = find_rsrc_dir_entry(bytes, rsrc_base, lang_dir_rel, Some(0x0409))
        .or_else(|| find_rsrc_dir_entry(bytes, rsrc_base, lang_dir_rel, None))
        .unwrap_or_else(|| panic!("missing language entry for resource {res_type}/{res_id}"));
    assert_eq!(
        lang_off & 0x8000_0000,
        0,
        "language entry must point to IMAGE_RESOURCE_DATA_ENTRY"
    );
    let data_entry_off = rsrc_base + lang_off as usize;
    let data_rva = pe_u32(bytes, data_entry_off);
    let data_size = pe_u32(bytes, data_entry_off + 4) as usize;
    let data_off = rva_to_file_offset(sections, data_rva);
    bytes
        .get(data_off..data_off + data_size)
        .unwrap_or_else(|| panic!("resource {res_type}/{res_id} data out of bounds"))
        .to_vec()
}

fn contains_utf16le(haystack: &[u8], needle: &str) -> bool {
    let utf16_bytes: Vec<u8> = needle.encode_utf16().flat_map(u16::to_le_bytes).collect();
    !utf16_bytes.is_empty()
        && haystack
            .windows(utf16_bytes.len())
            .any(|window| window == utf16_bytes.as_slice())
}

#[test]
fn embedded_pe_version_info_and_manifest_resources_are_valid() {
    let bytes = std::fs::read(BIN).expect("read agyrs binary");
    assert_eq!(
        bytes.get(0..2),
        Some(b"MZ".as_slice()),
        "expected MZ header"
    );
    let pe_off = pe_u32(&bytes, 0x3C) as usize;
    assert_eq!(
        bytes.get(pe_off..pe_off + 4),
        Some(b"PE\0\0".as_slice()),
        "expected PE signature"
    );

    let coff_off = pe_off + 4;
    let num_sections = usize::from(pe_u16(&bytes, coff_off + 2));
    let size_of_opt = usize::from(pe_u16(&bytes, coff_off + 16));
    let opt_off = coff_off + 20;
    let magic = pe_u16(&bytes, opt_off);
    let (num_dirs_off, data_dir_off) = match magic {
        0x020B => (opt_off + 108, opt_off + 112), // PE32+
        0x010B => (opt_off + 92, opt_off + 96),   // PE32
        other => panic!("unexpected PE optional header magic {other:#x}"),
    };
    let num_dirs = pe_u32(&bytes, num_dirs_off) as usize;
    assert!(num_dirs > 2, "PE missing resource data directory");
    let rsrc_rva = pe_u32(&bytes, data_dir_off + 16);
    let rsrc_size = pe_u32(&bytes, data_dir_off + 20);
    assert!(
        rsrc_rva != 0 && rsrc_size != 0,
        "PE resource table directory is empty"
    );

    let sec_table_off = opt_off + size_of_opt;
    let mut sections = Vec::with_capacity(num_sections);
    for idx in 0..num_sections {
        let base = sec_table_off + idx * 40;
        sections.push(PeSection {
            virtual_size: pe_u32(&bytes, base + 8),
            virtual_address: pe_u32(&bytes, base + 12),
            size_of_raw_data: pe_u32(&bytes, base + 16),
            pointer_to_raw_data: pe_u32(&bytes, base + 20),
        });
    }
    let rsrc_base = rva_to_file_offset(&sections, rsrc_rva);

    let pkg_ver = env!("CARGO_PKG_VERSION");
    let ver_core = pkg_ver.split(['-', '+']).next().unwrap_or("0.0.0");
    let mut parts = ver_core.split('.');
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

    // Verify embedded RT_MANIFEST (type 24, id 1)
    let manifest_raw = extract_pe_resource(&bytes, &sections, rsrc_base, 24, 1);
    let manifest_xml = std::str::from_utf8(&manifest_raw).expect("RT_MANIFEST must be UTF-8");
    assert!(manifest_xml.contains("<longPathAware"), "{manifest_xml}");
    assert!(manifest_xml.contains("asInvoker"), "{manifest_xml}");
    assert!(manifest_xml.contains("sbtxdy.agyrs"), "{manifest_xml}");
    let expected_asm_ver = format!("version=\"{major}.{minor}.{patch}.0\"");
    assert!(
        manifest_xml.contains(&expected_asm_ver),
        "manifest missing {expected_asm_ver}: {manifest_xml}"
    );
    if !pkg_ver.contains(['-', '+']) {
        assert!(manifest_xml.contains(pkg_ver), "{manifest_xml}");
    }

    // Verify embedded RT_VERSION (type 16, id 1)
    let version_raw = extract_pe_resource(&bytes, &sections, rsrc_base, 16, 1);
    assert!(
        version_raw.len() >= 92,
        "RT_VERSION too short: {} bytes",
        version_raw.len()
    );
    assert_eq!(
        usize::from(pe_u16(&version_raw, 0)),
        version_raw.len(),
        "VS_VERSIONINFO root wLength mismatch"
    );
    assert_eq!(pe_u16(&version_raw, 2), 52, "VS_FIXEDFILEINFO size");
    assert_eq!(pe_u16(&version_raw, 4), 0, "root wType must be binary");
    assert_eq!(
        pe_u32(&version_raw, 40),
        0xFEEF_04BD,
        "VS_FIXEDFILEINFO dwSignature"
    );
    let expected_ms = (u32::from(major) << 16) | u32::from(minor);
    let expected_ls = u32::from(patch) << 16;
    assert_eq!(pe_u32(&version_raw, 48), expected_ms, "dwFileVersionMS");
    assert_eq!(pe_u32(&version_raw, 52), expected_ls, "dwFileVersionLS");
    assert_eq!(pe_u32(&version_raw, 56), expected_ms, "dwProductVersionMS");
    assert_eq!(pe_u32(&version_raw, 60), expected_ls, "dwProductVersionLS");

    for expected in [
        "ProductName",
        "OriginalFilename",
        "agyrs.exe",
        "FileDescription",
        "StringFileInfo",
        "040904B0",
        "VarFileInfo",
        "Translation",
        pkg_ver,
    ] {
        assert!(
            contains_utf16le(&version_raw, expected),
            "RT_VERSION missing UTF-16LE string {expected:?}"
        );
    }
}

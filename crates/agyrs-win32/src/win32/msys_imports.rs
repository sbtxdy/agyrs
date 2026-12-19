//! Inspect PE imports without loading the image or reading the entire executable.
//! A native tool can share a directory with msys-2.0.dll or mention it in its data.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const MSYS_DLL: &[u8; 13] = b"msys-2.0.dll\0";

fn read_at<const N: usize>(file: &mut File, offset: u64) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn dword(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("fixed PE field"),
    )
}

fn invalid_image() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Cannot determine executable argv quoting from PE imports",
    )
}

pub(super) fn imports_msys(executable: &Path) -> io::Result<bool> {
    let mut image = File::open(executable)?;
    let dos = read_at::<64>(&mut image, 0)?;
    let pe = u64::from(dword(&dos, 0x3c));
    let header = read_at::<24>(&mut image, pe)?;
    if &dos[..2] != b"MZ" || &header[..4] != b"PE\0\0" {
        return Err(invalid_image());
    }
    let section_count = u16::from_le_bytes([header[6], header[7]]);
    let optional_size = u16::from_le_bytes([header[20], header[21]]);
    let optional = read_at::<128>(&mut image, pe + 24)?;
    let directories = match u16::from_le_bytes([optional[0], optional[1]]) {
        0x10b => 96,  // PE32
        0x20b => 112, // PE32+
        _ => return Err(invalid_image()),
    };
    if dword(&optional, directories - 4) < 2 {
        return Ok(false);
    }
    let imports = dword(&optional, directories + 8);
    if imports == 0 {
        return Ok(false);
    }
    // Windows accepts at most 96 sections. Only the fixed headers, import
    // descriptors and individual DLL names are needed, even for large runtimes.
    if section_count > 96 || usize::from(optional_size) < directories + 16 {
        return Err(invalid_image());
    }
    image.seek(SeekFrom::Start(pe + 24 + u64::from(optional_size)))?;
    let mut sections = vec![0; usize::from(section_count) * 40];
    image.read_exact(&mut sections)?;
    let file_offset = |rva: u32| {
        sections
            .as_chunks::<40>()
            .0
            .iter()
            .find_map(|section| {
                let offset = rva.checked_sub(dword(section, 12))?;
                (offset < dword(section, 16))
                    .then(|| u64::from(dword(section, 20)) + u64::from(offset))
            })
            .ok_or_else(invalid_image)
    };
    let table = file_offset(imports)?;
    // Stop at the null IMAGE_IMPORT_DESCRIPTOR and bound work on malformed files.
    for index in 0..1024 {
        let entry = read_at::<20>(&mut image, table + index * 20)?;
        let name = dword(&entry, 12);
        if name == 0 {
            return Ok(false);
        }
        let dll = read_at::<{ MSYS_DLL.len() }>(&mut image, file_offset(name)?)?;
        if dll.eq_ignore_ascii_case(MSYS_DLL) {
            return Ok(true);
        }
    }
    Err(invalid_image())
}

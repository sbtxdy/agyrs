//! Short revision of decoded, BOM-stripped text with CRLF normalized to LF, plus shared SHA-256 helpers.
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn sha256_hex(data: &[u8]) -> String {
    encode_hex_lower(&sha256_bytes(data))
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(encode_hex_lower(&digest))
}

pub struct ContentRevHasher(Sha256);

impl Default for ContentRevHasher {
    fn default() -> Self {
        Self(Sha256::new())
    }
}

impl ContentRevHasher {
    pub fn update(&mut self, normalized_lf: &str) {
        self.0.update(normalized_lf.as_bytes());
    }

    pub fn finish(self) -> String {
        let digest: [u8; 32] = self.0.finalize().into();
        encode_hex_lower(&digest[..6])
    }
}

pub fn content_rev(normalized_lf: &str) -> String {
    let mut hash = ContentRevHasher::default();
    hash.update(normalized_lf);
    hash.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_uses_standard_sha256_without_git_blob_header() {
        assert_eq!(content_rev("abc"), "ba7816bf8f01");
        assert_eq!(content_rev(""), "e3b0c44298fc");
    }
}

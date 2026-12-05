//! Embed the Windows application manifest (with `longPathAware`) into `agyrs.exe`.

use std::path::PathBuf;

fn main() {
    let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR") else {
        return;
    };
    let manifest = PathBuf::from(manifest_dir).join("agyrs.exe.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bin=agyrs=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=agyrs=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}

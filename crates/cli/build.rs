//! Embeds mkc's Windows manifest, `windows/mkc.manifest`, as the executable's manifest
//! resource.
//!
//! The build writes the compiled resource file itself, so no resource compiler and no `mt.exe`
//! is needed: cross builds on Linux link it the same way as builds on Windows, and the linker
//! is told to make no manifest of its own.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=windows/mkc.manifest");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo sets the crate's dir"));
    let manifest =
        fs::read(dir.join("windows").join("mkc.manifest")).expect("reading the manifest");
    let out = PathBuf::from(env::var("OUT_DIR").expect("cargo sets the output dir"));
    let resources = out.join("mkc.res");
    fs::write(&resources, resource_file(&manifest)).expect("writing the resource file");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
    println!("cargo:rustc-link-arg-bins={}", resources.display());
}

/// The resource type of an application manifest.
const RT_MANIFEST: u16 = 24;
/// The manifest Windows reads when it creates the process.
const CREATEPROCESS_MANIFEST_RESOURCE_ID: u16 = 1;
/// US English, the language resource compilers give manifests.
const LANGUAGE: u16 = 0x0409;
/// MOVEABLE | PURE, the flags resource compilers give manifests.
const FLAGS: u16 = 0x0030;

/// A compiled resource (.res) file holding `manifest` as the application manifest.
fn resource_file(manifest: &[u8]) -> Vec<u8> {
    let mut file = Vec::new();
    // Every .res file begins with an empty entry.
    entry_header(&mut file, 0, 0, 0, 0, 0);
    let size = u32::try_from(manifest.len()).expect("the manifest is small");
    entry_header(
        &mut file,
        size,
        RT_MANIFEST,
        CREATEPROCESS_MANIFEST_RESOURCE_ID,
        FLAGS,
        LANGUAGE,
    );
    file.extend_from_slice(manifest);
    while !file.len().is_multiple_of(4) {
        file.push(0);
    }
    file
}

/// A 32-byte resource entry header with a numbered type and name.
fn entry_header(file: &mut Vec<u8>, size: u32, kind: u16, name: u16, flags: u16, language: u16) {
    file.extend_from_slice(&size.to_le_bytes());
    file.extend_from_slice(&32u32.to_le_bytes());
    file.extend_from_slice(&[0xFF, 0xFF]);
    file.extend_from_slice(&kind.to_le_bytes());
    file.extend_from_slice(&[0xFF, 0xFF]);
    file.extend_from_slice(&name.to_le_bytes());
    // Data version, then flags and language, then version and characteristics.
    file.extend_from_slice(&0u32.to_le_bytes());
    file.extend_from_slice(&flags.to_le_bytes());
    file.extend_from_slice(&language.to_le_bytes());
    file.extend_from_slice(&0u32.to_le_bytes());
    file.extend_from_slice(&0u32.to_le_bytes());
}

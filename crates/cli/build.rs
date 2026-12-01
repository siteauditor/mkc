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
    // The DLLs mkc imports load from System32 only, never from the folder mkc sits in, where a
    // planted DLL would run with mkc's rights, elevated ones too
    // (LOAD_LIBRARY_SEARCH_SYSTEM32).
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
}

/// The resource type of an application manifest.
const RT_MANIFEST: u16 = 24;
/// The manifest Windows reads when it creates the process.
const CREATEPROCESS_MANIFEST_RESOURCE_ID: u16 = 1;
/// US English, the language resource compilers give manifests.
const LANGUAGE: u16 = 0x0409;
/// MOVEABLE | PURE, the flags resource compilers give manifests.
const FLAGS: u16 = 0x0030;

/// The resource type of one icon image.
const RT_ICON: u16 = 3;
/// The resource type of an icon, listing its images; the first is the executable's own.
const RT_GROUP_ICON: u16 = 14;
/// The icon's sizes, each a PNG image, as Windows Vista and later read them.
const ICON_SIZES: [u32; 5] = [16, 24, 32, 48, 256];

/// A compiled resource (.res) file holding `manifest` as the application manifest, and mkc's
/// icon, which Explorer, the taskbar and shortcuts show.
fn resource_file(manifest: &[u8]) -> Vec<u8> {
    let mut file = Vec::new();
    // Every .res file begins with an empty entry.
    entry_header(&mut file, 0, 0, 0, 0, 0);
    add(
        &mut file,
        RT_MANIFEST,
        CREATEPROCESS_MANIFEST_RESOURCE_ID,
        manifest,
    );
    // The icon's images, numbered from 1, and the group listing them.
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(
        &u16::try_from(ICON_SIZES.len())
            .expect("a few sizes")
            .to_le_bytes(),
    );
    for (index, size) in ICON_SIZES.into_iter().enumerate() {
        let id = u16::try_from(index + 1).expect("a few sizes");
        let image = mkc_core::tray::icon_png(mkc_core::tray::Tone::Connected, size);
        add(&mut file, RT_ICON, id, &image);
        // 256 is written as 0.
        let side = u8::try_from(size).unwrap_or(0);
        group.extend_from_slice(&[side, side, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(
            &u32::try_from(image.len())
                .expect("a small image")
                .to_le_bytes(),
        );
        group.extend_from_slice(&id.to_le_bytes());
    }
    add(&mut file, RT_GROUP_ICON, 1, &group);
    file
}

/// Adds the resource `data` as type `kind`, named `name`.
fn add(file: &mut Vec<u8>, kind: u16, name: u16, data: &[u8]) {
    let size = u32::try_from(data.len()).expect("the resource is small");
    entry_header(file, size, kind, name, FLAGS, LANGUAGE);
    file.extend_from_slice(data);
    while !file.len().is_multiple_of(4) {
        file.push(0);
    }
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

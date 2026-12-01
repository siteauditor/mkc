//! Embeds mkc's Windows manifest, `windows/mkc.manifest`, as the executable's manifest
//! resource, with mkc's icon and its version information, which Explorer's properties, Task
//! Manager and winget show.
//!
//! The build writes the compiled resource file itself, so no resource compiler and no `mt.exe`
//! is needed: cross builds on Linux link it the same way as builds on Windows, and the linker
//! is told to make no manifest of its own.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=windows/mkc.manifest");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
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
    add(
        &mut file,
        RT_VERSION,
        1,
        &version_info(env!("CARGO_PKG_VERSION")),
    );
    file
}

/// The resource type of version information.
const RT_VERSION: u16 = 16;

/// Version information, `VS_VERSIONINFO`, for the package version `version` such as `0.1.0` or
/// `0.1.0-dev`.
fn version_info(version: &str) -> Vec<u8> {
    let (numbers, prerelease) = match version.split_once('-') {
        Some((numbers, _)) => (numbers, true),
        None => (version, false),
    };
    let mut parts = numbers
        .split('.')
        .map(|part| part.parse::<u16>().expect("a numeric version"));
    let mut next = || u32::from(parts.next().unwrap_or(0));
    let (major, minor, patch) = (next(), next(), next());
    let (high, low) = ((major << 16) | minor, patch << 16);
    let mut fixed = Vec::new();
    for field in [
        0xFEEF_04BD, // the signature
        0x0001_0000, // the structure's version
        high,
        low,
        high,
        low,
        0x3F,                             // which flags are valid
        if prerelease { 0x2 } else { 0 }, // VS_FF_PRERELEASE
        0x0004_0004,                      // VOS_NT_WINDOWS32
        0x1,                              // VFT_APP
        0,
        0,
        0,
    ] {
        fixed.extend_from_slice(&u32::to_le_bytes(field));
    }
    let strings: Vec<Vec<u8>> = [
        ("CompanyName", "The mkc developers"),
        ("FileDescription", "mkc"),
        ("FileVersion", version),
        ("InternalName", "mkc"),
        ("LegalCopyright", "The mkc developers; MIT OR Apache-2.0"),
        ("OriginalFilename", "mkc.exe"),
        ("ProductName", "mkc"),
        ("ProductVersion", version),
    ]
    .into_iter()
    .map(|(key, value)| node(key, Value::Text(value), &[]))
    .collect();
    // US English, in Unicode (code page 1200).
    let table = node("040904B0", Value::None, &strings);
    let string_info = node("StringFileInfo", Value::None, &[table]);
    let translation = node("Translation", Value::Binary(&[0x09, 0x04, 0xB0, 0x04]), &[]);
    let var_info = node("VarFileInfo", Value::None, &[translation]);
    node(
        "VS_VERSION_INFO",
        Value::Binary(&fixed),
        &[string_info, var_info],
    )
}

/// A version information node's value.
enum Value<'a> {
    None,
    Text(&'a str),
    Binary(&'a [u8]),
}

/// A version information node: its length, its value's length and type, its key, its value
/// and its children, each starting on a four-byte boundary.
fn node(key: &str, value: Value<'_>, children: &[Vec<u8>]) -> Vec<u8> {
    let pad = |bytes: &mut Vec<u8>| {
        while !bytes.len().is_multiple_of(4) {
            bytes.push(0);
        }
    };
    let (value_length, kind, value_bytes): (usize, u16, Vec<u8>) = match value {
        Value::None => (0, 1, Vec::new()),
        // A text value's length counts UTF-16 units, its closing NUL too.
        Value::Text(text) => {
            let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
            let bytes = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
            (units.len(), 1, bytes)
        }
        Value::Binary(bytes) => (bytes.len(), 0, bytes.to_vec()),
    };
    let mut node = vec![0, 0];
    node.extend_from_slice(
        &u16::try_from(value_length)
            .expect("a short value")
            .to_le_bytes(),
    );
    node.extend_from_slice(&kind.to_le_bytes());
    for unit in key.encode_utf16().chain([0]) {
        node.extend_from_slice(&unit.to_le_bytes());
    }
    pad(&mut node);
    node.extend_from_slice(&value_bytes);
    for child in children {
        pad(&mut node);
        node.extend_from_slice(child);
    }
    let length = u16::try_from(node.len()).expect("a small node");
    node[..2].copy_from_slice(&length.to_le_bytes());
    node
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

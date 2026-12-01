//! `cargo xtask check-imports`: proves an executable needs nothing the operating system lacks,
//! meaning only Windows' own DLLs, or only glibc no newer than the baseline.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use goblin::elf::Elf;
use goblin::pe::PE;

/// The oldest glibc release builds must run on: RHEL 8 and Debian 10 ship it.
pub const GLIBC_BASELINE: &str = "2.28";

/// Shared objects that belong to glibc itself on every glibc distribution, plus the GCC
/// unwinder, which glibc itself loads and every such distribution installs.
const GLIBC_LIBRARIES: &[&str] = &[
    "ld-linux-aarch64.so.1",
    "ld-linux-x86-64.so.2",
    "libc.so.6",
    "libdl.so.2",
    "libgcc_s.so.1",
    "libm.so.6",
    "libpthread.so.0",
    "librt.so.1",
    "libutil.so.1",
];

/// DLLs present on every Windows 10 and 11 installation. Extend it only with DLLs that Windows
/// itself ships in System32.
const WINDOWS_DLLS: &[&str] = &[
    "advapi32.dll",
    "bcrypt.dll",
    "bcryptprimitives.dll",
    "cfgmgr32.dll",
    "combase.dll",
    "comctl32.dll",
    "comdlg32.dll",
    "crypt32.dll",
    "d2d1.dll",
    "d3d11.dll",
    "d3d12.dll",
    "d3dcompiler_47.dll",
    "dbghelp.dll",
    "dnsapi.dll",
    "dwmapi.dll",
    "dwrite.dll",
    "dxgi.dll",
    "gdi32.dll",
    "hid.dll",
    "imm32.dll",
    "iphlpapi.dll",
    "kernel32.dll",
    "kernelbase.dll",
    "mswsock.dll",
    "ncrypt.dll",
    "netapi32.dll",
    "ntdll.dll",
    "ole32.dll",
    "oleaut32.dll",
    "opengl32.dll",
    "powrprof.dll",
    "propsys.dll",
    "psapi.dll",
    "rpcrt4.dll",
    "secur32.dll",
    "setupapi.dll",
    "shcore.dll",
    "shell32.dll",
    "shlwapi.dll",
    // UI Automation, through which the settings window reaches screen readers.
    "uiautomationcore.dll",
    "user32.dll",
    "userenv.dll",
    "uxtheme.dll",
    "version.dll",
    "windowscodecs.dll",
    "winmm.dll",
    "wintrust.dll",
    "ws2_32.dll",
    "wtsapi32.dll",
];

/// C and C++ runtime DLLs. Any of them means the static CRT did not take effect, and some
/// (`vcruntime140.dll`, `msvcp140.dll`) are absent from a fresh Windows install.
const RUNTIME_DLL_PREFIXES: &[&str] = &[
    "api-ms-win-crt-",
    "concrt",
    "libgcc",
    "libstdc++",
    "libwinpthread",
    "msvcp",
    "msvcr",
    "ucrtbase",
    "vccorlib",
    "vcruntime",
];

/// What one executable imports and whether that is allowed.
pub struct Report {
    pub kind: String,
    pub libraries: Vec<String>,
    pub notes: Vec<String>,
    pub violations: Vec<String>,
}

impl Report {
    fn new(kind: String) -> Self {
        Self {
            kind,
            libraries: Vec::new(),
            notes: Vec::new(),
            violations: Vec::new(),
        }
    }

    pub fn print(&self, path: &Path) {
        let verdict = if self.violations.is_empty() {
            "ok"
        } else {
            "FAILED"
        };
        println!("{}: {}, {verdict}", path.display(), self.kind);
        let imports = if self.libraries.is_empty() {
            "nothing".to_owned()
        } else {
            self.libraries.join(", ")
        };
        println!("  imports {imports}");
        for note in &self.notes {
            println!("  {note}");
        }
        for violation in &self.violations {
            println!("  error: {violation}");
        }
    }
}

pub fn run(files: &[PathBuf], max_glibc: &str) -> Result<()> {
    let baseline = parse_version(max_glibc)
        .with_context(|| format!("{max_glibc} is not a glibc version such as 2.28"))?;
    let mut failed = 0;
    for file in files {
        let report = check(file, baseline)?;
        report.print(file);
        if !report.violations.is_empty() {
            failed += 1;
        }
    }
    ensure!(
        failed == 0,
        "{failed} of {} executables import libraries a user would have to install",
        files.len()
    );
    Ok(())
}

pub fn check(path: &Path, glibc_baseline: (u32, u32)) -> Result<Report> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let parsing = || format!("parsing {}", path.display());
    if bytes.starts_with(b"\x7fELF") {
        let elf = Elf::parse(&bytes).with_context(parsing)?;
        Ok(check_elf(&elf, glibc_baseline))
    } else if bytes.starts_with(b"MZ") {
        let pe = PE::parse(&bytes).with_context(parsing)?;
        Ok(check_pe(&pe, &bytes))
    } else {
        bail!("{} is neither an ELF nor a PE executable", path.display())
    }
}

fn check_elf(elf: &Elf<'_>, glibc_baseline: (u32, u32)) -> Report {
    let arch = match elf.header.e_machine {
        goblin::elf::header::EM_X86_64 => "x86_64".to_owned(),
        goblin::elf::header::EM_AARCH64 => "aarch64".to_owned(),
        other => format!("machine {other}"),
    };
    let mut report = Report::new(format!("ELF {arch}"));
    for &library in &elf.libraries {
        report.libraries.push(library.to_owned());
        if !GLIBC_LIBRARIES.contains(&library) {
            report.violations.push(format!(
                "{library} is not part of glibc, so users would have to install it"
            ));
        }
    }
    for path in elf.rpaths.iter().chain(&elf.runpaths) {
        report
            .violations
            .push(format!("searches {path} for bundled libraries"));
    }

    let mut newest = None;
    if let Some(verneed) = &elf.verneed {
        for needed in verneed.iter() {
            for version in needed.iter() {
                let Some(name) = elf.dynstrtab.get_at(version.vna_name) else {
                    continue;
                };
                if name == "GLIBC_PRIVATE" {
                    report
                        .violations
                        .push("uses GLIBC_PRIVATE symbols, which change between releases".into());
                } else if let Some(version) = name.strip_prefix("GLIBC_").and_then(parse_version) {
                    newest = newest.max(Some(version));
                }
            }
        }
    }
    match newest {
        Some((major, minor)) if (major, minor) > glibc_baseline => {
            report.violations.push(format!(
                "needs glibc {major}.{minor}, newer than the {}.{} baseline",
                glibc_baseline.0, glibc_baseline.1
            ));
        }
        Some((major, minor)) => report
            .notes
            .push(format!("runs on glibc {major}.{minor} and newer")),
        None => report.notes.push("uses no versioned glibc symbols".into()),
    }
    report
}

/// LOAD_LIBRARY_SEARCH_SYSTEM32: imported DLLs come from System32 only.
const SYSTEM32_ONLY: u16 = 0x800;

fn check_pe(pe: &PE<'_>, bytes: &[u8]) -> Report {
    let arch = match pe.header.coff_header.machine {
        0x8664 => "x86_64".to_owned(),
        0xaa64 => "aarch64".to_owned(),
        other => format!("machine {other:#06x}"),
    };
    let mut report = Report::new(format!("PE {arch}"));
    for &dll in &pe.libraries {
        report.libraries.push(dll.to_owned());
        if let Err(problem) = windows_dll_verdict(dll) {
            report.violations.push(problem);
        }
    }
    match dependent_load_flags(pe, bytes) {
        Some(flags) if flags & SYSTEM32_ONLY != 0 => {
            report
                .notes
                .push("loads its DLLs from System32 only".to_owned());
        }
        flags => report.violations.push(format!(
            "its imports may load from its own folder (DependentLoadFlags {flags:?}), where a \
             planted DLL would run with its rights"
        )),
    }
    report
}

/// The `DependentLoadFlags` of a 64-bit executable's load configuration, if it has one.
fn dependent_load_flags(pe: &PE<'_>, bytes: &[u8]) -> Option<u16> {
    let optional = pe.header.optional_header?;
    let directory = *optional.data_directories.get_load_config_table()?;
    let section = pe.sections.iter().find(|section| {
        let start = section.virtual_address;
        let size = section.virtual_size.max(section.size_of_raw_data);
        directory.virtual_address >= start && directory.virtual_address < start + size
    })?;
    let offset = (directory.virtual_address - section.virtual_address + section.pointer_to_raw_data)
        as usize;
    // IMAGE_LOAD_CONFIG_DIRECTORY64 holds the field at 0x4E, behind its size at 0.
    let size = u32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?) as usize;
    if size < 0x50 {
        return Some(0);
    }
    let field = bytes.get(offset + 0x4E..offset + 0x50)?;
    Some(u16::from_le_bytes(field.try_into().ok()?))
}

fn windows_dll_verdict(dll: &str) -> Result<(), String> {
    let name = dll.to_ascii_lowercase();
    if RUNTIME_DLL_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        return Err(format!(
            "{dll} is a C runtime DLL; link the CRT statically with -C target-feature=+crt-static"
        ));
    }
    // api-ms-win-* names are API sets, which Windows resolves to its own DLLs.
    if name.starts_with("api-ms-win-") || WINDOWS_DLLS.contains(&name.as_str()) {
        Ok(())
    } else {
        Err(format!(
            "{dll} is not part of Windows, so it would have to ship beside the .exe"
        ))
    }
}

/// Parses `2.28` or `2.2.5` into (major, minor); a patch level never matters for the baseline.
pub fn parse_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = match parts.next() {
        Some(minor) => minor.parse().ok()?,
        None => 0,
    };
    Some((major, minor))
}

#[cfg(test)]
mod tests {
    use super::{check, parse_version, windows_dll_verdict};

    #[test]
    fn glibc_versions_compare_numerically() {
        assert_eq!(parse_version("2.28"), Some((2, 28)));
        assert_eq!(parse_version("2.2.5"), Some((2, 2)));
        assert_eq!(parse_version("PRIVATE"), None);
        assert!(parse_version("2.17") < parse_version("2.28"));
        assert!(parse_version("2.34") > parse_version("2.28"));
    }

    #[test]
    fn windows_dll_policy() {
        assert!(windows_dll_verdict("KERNEL32.dll").is_ok());
        assert!(windows_dll_verdict("api-ms-win-core-synch-l1-2-0.dll").is_ok());
        assert!(
            windows_dll_verdict("VCRUNTIME140.dll")
                .unwrap_err()
                .contains("+crt-static")
        );
        assert!(windows_dll_verdict("api-ms-win-crt-runtime-l1-1-0.dll").is_err());
        assert!(windows_dll_verdict("Qt6Core.dll").is_err());
    }

    #[test]
    fn reads_its_own_test_executable() {
        let exe = std::env::current_exe().unwrap();
        let report = check(&exe, (2, 28)).unwrap();
        assert!(!report.libraries.is_empty(), "{}", report.kind);
    }
}

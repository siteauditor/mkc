//! `cargo xtask package`: turns the release executables in `target/dist` into what a release
//! publishes:
//!
//! - the executables themselves, which are the downloads;
//! - `.deb` and `.rpm` packages for Linux, built by `dpkg-deb` and `rpmbuild`;
//! - winget's manifests for Windows, where the executable is its own installer;
//! - the license notices of the third-party code built into mkc;
//! - `SHA256SUMS`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::workspace_root;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const APP_ID: &str = mkc_core::desktop::APP_ID;
const HOMEPAGE: &str = "https://github.com/siteauditor/mkc";
const PUBLISHER: &str = "The mkc developers";
const MAINTAINER: &str = "The mkc developers <develop@reviewmysite.app>";
const LICENSE: &str = "MIT OR Apache-2.0";
const SUMMARY: &str = "Share one mouse, keyboard and clipboard across machines";
/// The longer description, as paragraphs.
const DESCRIPTION: [&str; 3] = [
    "mkc shares one mouse, keyboard and clipboard between Windows and Linux computers on a \
     local network: the pointer moves to the next screen at its edge, and what is copied on one \
     machine pastes on another, text, images and files alike.",
    "Machines pair with a short code and then trust only each other's keys. Everything travels \
     encrypted over QUIC.",
    "On Linux it works on GNOME and KDE through the desktop portals, on Sway and other wlroots \
     compositors, and on X11.",
];
/// The winget package's identifier.
const WINGET_ID: &str = "siteauditor.mkc";
/// The icon sizes the Linux packages install.
const ICON_SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

/// A Linux target: its Rust triple, and the architecture as Debian and RPM name it.
const LINUX: [(&str, &str, &str); 2] = [
    ("x86_64-unknown-linux-gnu", "amd64", "x86_64"),
    ("aarch64-unknown-linux-gnu", "arm64", "aarch64"),
];
/// A Windows target: its Rust triple, and the architecture as winget names it.
const WINDOWS: [(&str, &str); 2] = [
    ("x86_64-pc-windows-msvc", "x64"),
    ("aarch64-pc-windows-msvc", "arm64"),
];

pub struct Options {
    pub dist: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub url: Option<String>,
    pub without: Vec<String>,
}

pub fn run(options: &Options) -> Result<()> {
    let root = workspace_root();
    let dist = options
        .dist
        .clone()
        .unwrap_or_else(|| root.join("target").join("dist"));
    let out = options
        .out
        .clone()
        .unwrap_or_else(|| root.join("target").join("release-assets"));
    let url = options
        .url
        .clone()
        .unwrap_or_else(|| format!("{HOMEPAGE}/releases/download/v{VERSION}"));
    let skip = |part: &str| options.without.iter().any(|skipped| skipped == part);
    if out.exists() {
        fs::remove_dir_all(&out).with_context(|| format!("emptying {}", out.display()))?;
    }
    fs::create_dir_all(&out)?;
    let work = root.join("target").join("package-work");
    if work.exists() {
        fs::remove_dir_all(&work)?;
    }
    fs::create_dir_all(&work)?;

    // The executables, as built.
    let mut found = 0;
    for target in LINUX
        .iter()
        .map(|linux| linux.0)
        .chain(WINDOWS.iter().map(|windows| windows.0))
    {
        let name = executable_name(target);
        let built = dist.join(&name);
        if built.exists() {
            fs::copy(&built, out.join(&name))?;
            found += 1;
        } else {
            println!("no {name} in {}: skipped", dist.display());
        }
    }
    ensure!(found > 0, "no release executables in {}", dist.display());

    let notices = out.join("THIRD-PARTY-LICENSES.txt");
    fs::write(&notices, third_party_notices()?)?;
    println!("wrote {}", notices.display());

    for (target, deb_arch, rpm_arch) in LINUX {
        let binary = out.join(executable_name(target));
        if !binary.exists() {
            continue;
        }
        let stage = work.join(target);
        let installed = stage_linux(&stage, &binary, &notices)?;
        if !skip("deb") {
            let deb = deb(&stage, &work, deb_arch, installed, &out)?;
            println!("built {}", deb.display());
        }
        if !skip("rpm") {
            let rpm = rpm(&stage, &work, rpm_arch, &out)?;
            println!("built {}", rpm.display());
        }
    }

    if !skip("winget") {
        let manifests = winget(&out, &url, &work.join("winget"))?;
        // The manifests are for winget's repository, not for the release's downloads.
        let kept = root.join("target").join("winget");
        if kept.exists() {
            fs::remove_dir_all(&kept)?;
        }
        copy_tree(&manifests, &kept)?;
        println!("wrote winget's manifests to {}", kept.display());
    }

    let sums = checksums(&out)?;
    fs::write(out.join("SHA256SUMS"), sums)?;
    println!("wrote {}", out.join("SHA256SUMS").display());
    fs::remove_dir_all(&work)?;
    Ok(())
}

fn executable_name(target: &str) -> String {
    let suffix = if target.contains("-windows-") {
        ".exe"
    } else {
        ""
    };
    format!("mkc-{VERSION}-{target}{suffix}")
}

/// The version as Debian and RPM order it: a prerelease such as `0.1.0-dev` becomes
/// `0.1.0~dev`, which sorts before `0.1.0`.
fn package_version() -> String {
    VERSION.replacen('-', "~", 1)
}

/// Lays out what a Linux package installs under `stage`, and returns its size in bytes.
fn stage_linux(stage: &Path, binary: &Path, notices: &Path) -> Result<u64> {
    let put = |path: &str, data: &[u8], mode: u32| -> Result<u64> {
        let target = stage.join(path);
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&target, data).with_context(|| format!("writing {}", target.display()))?;
        set_mode(&target, mode)?;
        Ok(data.len() as u64)
    };
    let mut size = 0;
    size += put("usr/bin/mkc", &fs::read(binary)?, 0o755)?;
    size += put(
        &format!("usr/share/applications/{APP_ID}.desktop"),
        mkc_core::desktop::entry("mkc").as_bytes(),
        0o644,
    )?;
    for side in ICON_SIZES {
        let icon = mkc_core::tray::icon_png(mkc_core::tray::Tone::Connected, side);
        size += put(
            &format!("usr/share/icons/hicolor/{side}x{side}/apps/{APP_ID}.png"),
            &icon,
            0o644,
        )?;
    }
    size += put(
        &format!("usr/share/metainfo/{APP_ID}.metainfo.xml"),
        metainfo().as_bytes(),
        0o644,
    )?;
    let root = workspace_root();
    let mit = fs::read_to_string(root.join("LICENSE-MIT"))?;
    let apache = fs::read_to_string(root.join("LICENSE-APACHE"))?;
    size += put(
        "usr/share/doc/mkc/copyright",
        copyright(&mit, &apache).as_bytes(),
        0o644,
    )?;
    size += put("usr/share/doc/mkc/LICENSE-MIT", mit.as_bytes(), 0o644)?;
    size += put("usr/share/doc/mkc/LICENSE-APACHE", apache.as_bytes(), 0o644)?;
    size += put(
        "usr/share/doc/mkc/THIRD-PARTY-LICENSES.txt",
        &fs::read(notices)?,
        0o644,
    )?;
    // Folders as packages have them, whatever this machine's umask.
    set_dir_modes(stage)?;
    Ok(size)
}

fn set_dir_modes(dir: &Path) -> Result<()> {
    set_mode(dir, 0o755)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            set_dir_modes(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting the mode of {}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// The Debian copyright file, in the machine-readable format, with both licenses in full.
fn copyright(mit: &str, apache: &str) -> String {
    let indent = |text: &str| {
        text.lines()
            .map(|line| {
                if line.trim().is_empty() {
                    " .".to_owned()
                } else {
                    format!(" {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/\n\
         Upstream-Name: mkc\n\
         Source: {HOMEPAGE}\n\
         \n\
         Files: *\n\
         Copyright: {PUBLISHER}\n\
         License: MIT or Apache-2.0\n\
         Comment: The code of others built into mkc, and its licenses, are listed in\n \
         /usr/share/doc/mkc/THIRD-PARTY-LICENSES.txt.\n\
         \n\
         License: MIT\n{}\n\
         \n\
         License: Apache-2.0\n{}\n",
        indent(mit),
        indent(apache)
    )
}

/// mkc's AppStream metadata, which software centres show.
fn metainfo() -> String {
    let paragraphs: String = DESCRIPTION
        .iter()
        .map(|paragraph| format!("    <p>{}</p>\n", xml_escape(paragraph)))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <component type=\"desktop-application\">\n  \
         <id>{APP_ID}</id>\n  \
         <metadata_license>CC0-1.0</metadata_license>\n  \
         <project_license>{LICENSE}</project_license>\n  \
         <name>mkc</name>\n  \
         <summary>{SUMMARY}</summary>\n  \
         <description>\n{paragraphs}  </description>\n  \
         <launchable type=\"desktop-id\">{APP_ID}.desktop</launchable>\n  \
         <url type=\"homepage\">{HOMEPAGE}</url>\n  \
         <url type=\"bugtracker\">{HOMEPAGE}/issues</url>\n  \
         <developer id=\"io.github.siteauditor\">\n    <name>{PUBLISHER}</name>\n  </developer>\n  \
         <content_rating type=\"oars-1.1\"/>\n  \
         <provides>\n    <binary>mkc</binary>\n  </provides>\n  \
         <releases>\n    <release version=\"{VERSION}\" date=\"{}\"/>\n  </releases>\n\
         </component>\n",
        today()
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Today's date in UTC, as `YYYY-MM-DD`.
fn today() -> String {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() / 86_400);
    let (year, month, day) = civil_from_days(i64::try_from(days).unwrap_or(0));
    format!("{year:04}-{month:02}-{day:02}")
}

/// The calendar date of `days` after 1970-01-01, by Howard Hinnant's algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Builds the `.deb` from `stage`, of `installed` bytes, into `out`.
fn deb(stage: &Path, work: &Path, arch: &str, installed: u64, out: &Path) -> Result<PathBuf> {
    let root = work.join(format!("deb-{arch}"));
    copy_tree(stage, &root)?;
    set_dir_modes(&root)?;
    let description: String = DESCRIPTION
        .iter()
        .map(|paragraph| wrap(paragraph, 78, " "))
        .collect::<Vec<_>>()
        .join("\n .\n");
    let control = format!(
        "Package: mkc\n\
         Version: {}\n\
         Architecture: {arch}\n\
         Maintainer: {MAINTAINER}\n\
         Installed-Size: {}\n\
         Depends: libc6 (>= 2.28)\n\
         Section: utils\n\
         Priority: optional\n\
         Homepage: {HOMEPAGE}\n\
         Description: {SUMMARY}\n{description}\n",
        package_version(),
        installed.div_ceil(1024)
    );
    let debian = root.join("DEBIAN");
    fs::create_dir_all(&debian)?;
    fs::write(debian.join("control"), control)?;
    set_mode(&debian.join("control"), 0o644)?;
    let deb = out.join(format!("mkc_{}_{arch}.deb", package_version()));
    run_tool(
        Command::new("dpkg-deb")
            .args(["-Zxz", "--root-owner-group", "--build"])
            .arg(&root)
            .arg(&deb),
        "dpkg-deb",
    )?;
    Ok(deb)
}

/// Builds the `.rpm` from `stage` into `out`.
fn rpm(stage: &Path, work: &Path, arch: &str, out: &Path) -> Result<PathBuf> {
    let top = work.join(format!("rpm-{arch}"));
    fs::create_dir_all(top.join("SPECS"))?;
    let description = DESCRIPTION.join("\n\n");
    let spec = format!(
        "Name: mkc\n\
         Version: {}\n\
         Release: 1\n\
         Summary: {SUMMARY}\n\
         License: {LICENSE}\n\
         URL: {HOMEPAGE}\n\
         # The executable is built already, for the architecture `--target` names, whatever\n\
         # machine builds the package.\n\
         AutoReqProv: no\n\
         Requires: glibc >= 2.28\n\
         \n\
         %description\n{description}\n\
         \n\
         %install\n\
         cp -a {}/. %{{buildroot}}/\n\
         \n\
         %files\n\
         %defattr(-,root,root,-)\n\
         /usr/bin/mkc\n\
         /usr/share/applications/{APP_ID}.desktop\n\
         /usr/share/icons/hicolor/*/apps/{APP_ID}.png\n\
         /usr/share/metainfo/{APP_ID}.metainfo.xml\n\
         %license /usr/share/doc/mkc/LICENSE-MIT\n\
         %license /usr/share/doc/mkc/LICENSE-APACHE\n\
         /usr/share/doc/mkc/copyright\n\
         /usr/share/doc/mkc/THIRD-PARTY-LICENSES.txt\n",
        package_version(),
        stage.display()
    );
    let spec_path = top.join("SPECS").join("mkc.spec");
    fs::write(&spec_path, spec)?;
    run_tool(
        Command::new("rpmbuild")
            .arg("-bb")
            .args(["--target", arch])
            .arg("--define")
            .arg(format!("_topdir {}", top.display()))
            // Nothing to strip, compress or split off: the executable is final as it is.
            .args(["--define", "debug_package %{nil}"])
            .args(["--define", "__os_install_post %{nil}"])
            .args(["--define", "_build_id_links none"])
            // xz, which every rpm reads, back to RHEL 8's, which mkc runs on.
            .args(["--define", "_binary_payload w9.xzdio"])
            .arg(&spec_path),
        "rpmbuild",
    )?;
    let name = format!("mkc-{}-1.{arch}.rpm", package_version());
    let built = top.join("RPMS").join(arch).join(&name);
    let rpm = out.join(&name);
    fs::copy(&built, &rpm).with_context(|| format!("finding {}", built.display()))?;
    Ok(rpm)
}

fn run_tool(command: &mut Command, name: &str) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("running {name}; is it installed?"))?;
    ensure!(status.success(), "{name} failed");
    Ok(())
}

/// Writes winget's three manifests for the Windows executables in `out`, downloaded from `url`,
/// under `dir`, and returns that folder.
fn winget(out: &Path, url: &str, dir: &Path) -> Result<PathBuf> {
    let mut installers = String::new();
    for (target, arch) in WINDOWS {
        let name = executable_name(target);
        let path = out.join(&name);
        if !path.exists() {
            continue;
        }
        let sha256 = hex(&Sha256::digest(fs::read(&path)?)).to_uppercase();
        // The executable is its own installer: for this user, or as the Windows service for
        // every user, which takes an administrator.
        for (scope, switch, elevation) in [
            ("user", "install --user", ""),
            (
                "machine",
                "install --system",
                "  ElevationRequirement: elevationRequired\n",
            ),
        ] {
            write!(
                installers,
                "- Architecture: {arch}\n  \
                 Scope: {scope}\n  \
                 InstallerUrl: {url}/{name}\n  \
                 InstallerSha256: {sha256}\n  \
                 InstallerSwitches:\n    \
                 Silent: {switch}\n    \
                 SilentWithProgress: {switch}\n\
                 {elevation}"
            )?;
        }
    }
    ensure!(
        !installers.is_empty(),
        "no Windows executables for winget's manifests"
    );
    let header = |kind: &str| {
        format!(
            "# yaml-language-server: $schema=https://aka.ms/winget-manifest.{kind}.1.10.0.schema.json\n\
             PackageIdentifier: {WINGET_ID}\n\
             PackageVersion: {VERSION}\n"
        )
    };
    let version = format!(
        "{}DefaultLocale: en-US\nManifestType: version\nManifestVersion: 1.10.0\n",
        header("version")
    );
    let installer = format!(
        "{}InstallerType: exe\n\
         InstallModes:\n- silent\n- silentWithProgress\n\
         UpgradeBehavior: install\n\
         Commands:\n- mkc\n\
         AppsAndFeaturesEntries:\n- DisplayName: mkc\n  Publisher: {}\n  ProductCode: mkc\n\
         MinimumOSVersion: 10.0.17763.0\n\
         Installers:\n{installers}\
         ManifestType: installer\nManifestVersion: 1.10.0\n",
        header("installer"),
        yaml_text(PUBLISHER)
    );
    let locale = format!(
        "{}PackageLocale: en-US\n\
         Publisher: {}\n\
         PublisherUrl: https://github.com/siteauditor\n\
         PackageName: mkc\n\
         PackageUrl: {HOMEPAGE}\n\
         License: {}\n\
         LicenseUrl: {HOMEPAGE}#license\n\
         ShortDescription: {}\n\
         Description: {}\n\
         Moniker: mkc\n\
         Tags:\n- kvm\n- mouse\n- keyboard\n- clipboard\n- sharing\n\
         ManifestType: defaultLocale\nManifestVersion: 1.10.0\n",
        header("defaultLocale"),
        yaml_text(PUBLISHER),
        yaml_text(LICENSE),
        yaml_text(SUMMARY),
        yaml_text(&DESCRIPTION.join(" "))
    );
    let folder = dir
        .join("manifests")
        .join("s")
        .join("siteauditor")
        .join("mkc")
        .join(VERSION);
    fs::create_dir_all(&folder)?;
    fs::write(folder.join(format!("{WINGET_ID}.yaml")), version)?;
    fs::write(
        folder.join(format!("{WINGET_ID}.installer.yaml")),
        installer,
    )?;
    fs::write(
        folder.join(format!("{WINGET_ID}.locale.en-US.yaml")),
        locale,
    )?;
    Ok(dir.to_path_buf())
}

/// `text` as a double-quoted YAML scalar, which JSON's string syntax is: free text may hold a
/// colon and a space, which an unquoted value would read as the start of a key.
fn yaml_text(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_default()
}

/// `SHA256SUMS` for the files in `dir`, as `sha256sum --check` reads it.
fn checksums(dir: &Path) -> Result<String> {
    let mut names: Vec<String> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    let mut sums = String::new();
    for name in names {
        let digest = Sha256::digest(fs::read(dir.join(&name))?);
        writeln!(sums, "{}  {name}", hex(&digest))?;
    }
    Ok(sums)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// `text` wrapped at `width`, each line after `indent`.
fn wrap(text: &str, width: usize, indent: &str) -> String {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && indent.len() + line.len() + 1 + word.len() > width {
            lines.push(format!("{indent}{line}"));
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(format!("{indent}{line}"));
    }
    lines.join("\n")
}

/// The license notices of every third-party crate built into mkc, with each crate's license
/// files in full, as the licenses of most require of copies of the code.
fn third_party_notices() -> Result<String> {
    // What each release target builds in: code for other platforms is left out.
    let mut all: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for target in LINUX
        .iter()
        .map(|linux| linux.0)
        .chain(WINDOWS.iter().map(|windows| windows.0))
    {
        for package in built_in(target)? {
            if let Some(id) = package["id"].as_str() {
                all.insert(id.to_owned(), package);
            }
        }
    }
    let mut third_party: Vec<&serde_json::Value> = all.values().collect();
    third_party.sort_by_key(|package| {
        (
            package["name"].as_str().unwrap_or_default().to_owned(),
            package["version"].as_str().unwrap_or_default().to_owned(),
        )
    });
    notices_text(&third_party)
}

/// The third-party packages mkc-cli depends on to run, transitively, when built for `target`:
/// not those that only build or test it.
fn built_in(target: &str) -> Result<Vec<serde_json::Value>> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let output = Command::new(cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--filter-platform",
        ])
        .arg(target)
        .current_dir(workspace_root())
        .output()
        .context("running cargo metadata")?;
    ensure!(
        output.status.success(),
        "cargo metadata failed for {target}"
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let packages: BTreeMap<&str, &serde_json::Value> = metadata["packages"]
        .as_array()
        .context("cargo metadata listed no packages")?
        .iter()
        .filter_map(|package| Some((package["id"].as_str()?, package)))
        .collect();
    let nodes: BTreeMap<&str, &serde_json::Value> = metadata["resolve"]["nodes"]
        .as_array()
        .context("cargo metadata resolved nothing")?
        .iter()
        .filter_map(|node| Some((node["id"].as_str()?, node)))
        .collect();
    let Some(cli) = packages
        .iter()
        .find(|(_, package)| package["name"] == "mkc-cli")
        .map(|(id, _)| *id)
    else {
        bail!("cargo metadata did not list mkc-cli");
    };
    // What mkc-cli depends on to run, transitively: not what only builds or tests it.
    let mut reached: BTreeSet<&str> = BTreeSet::new();
    let mut queue = vec![cli];
    while let Some(id) = queue.pop() {
        if !reached.insert(id) {
            continue;
        }
        let Some(node) = nodes.get(id) else {
            continue;
        };
        for dep in node["deps"].as_array().into_iter().flatten() {
            let normal = dep["dep_kinds"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|kind| kind["kind"].is_null());
            if normal && let Some(pkg) = dep["pkg"].as_str() {
                queue.push(pkg);
            }
        }
    }
    Ok(reached
        .iter()
        .filter_map(|id| packages.get(id).copied())
        // Workspace members have no source: they are mkc's own.
        .filter(|package| !package["source"].is_null())
        .cloned()
        .collect())
}

/// The notices of `third_party`, sorted by name.
fn notices_text(third_party: &[&serde_json::Value]) -> Result<String> {
    let mut without_files: BTreeSet<String> = BTreeSet::new();
    let mut text = format!(
        "Third-party code built into mkc {VERSION}\n\
         ==========================================\n\n\
         mkc is licensed under {LICENSE}. It is built with the following {} crates, each under \
         its own license, given below with the license texts each crate ships.\n",
        third_party.len()
    );
    for package in third_party {
        let name = package["name"].as_str().unwrap_or_default();
        let version = package["version"].as_str().unwrap_or_default();
        let license = package["license"]
            .as_str()
            .unwrap_or("see its license file");
        writeln!(text, "\n\n{}\n{name} {version}: {license}", "-".repeat(78))?;
        if let Some(repository) = package["repository"].as_str() {
            writeln!(text, "{repository}")?;
        }
        let dir = Path::new(package["manifest_path"].as_str().unwrap_or_default())
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let mut files: Vec<PathBuf> = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && is_license_file(path))
            .collect();
        files.sort();
        if files.is_empty() {
            let authors: Vec<&str> = package["authors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            if !authors.is_empty() {
                writeln!(text, "Copyright: {}", authors.join(", "))?;
            }
            if name == "slint" || name.starts_with("i-slint-") || name.starts_with("slint-") {
                writeln!(
                    text,
                    "\nmkc uses Slint under the Slint Royalty-free Desktop, Mobile, and Web \
                     Applications License 2.0: https://slint.dev/terms-and-conditions#royalty-free"
                )?;
            } else {
                writeln!(
                    text,
                    "\nThe crate ships no license file; the standard text of {license} is at \
                     the end."
                )?;
                without_files.insert(license.to_owned());
            }
        }
        for file in files {
            let contents = fs::read_to_string(&file).unwrap_or_default();
            writeln!(
                text,
                "\n{}:\n\n{}",
                file.file_name().unwrap_or_default().to_string_lossy(),
                contents.trim_end()
            )?;
        }
    }
    // The standard texts, for the crates that ship none of their own.
    let root = workspace_root();
    let apache = fs::read_to_string(root.join("LICENSE-APACHE"))?;
    let mit = fs::read_to_string(root.join("LICENSE-MIT"))?;
    let mit = mit
        .find("Permission is hereby granted")
        .map_or(mit.as_str(), |start| &mit[start..]);
    let named = |id: &str| without_files.iter().any(|license| license.contains(id));
    if named("MIT") || named("Apache-2.0") {
        writeln!(text, "\n\n{}\nStandard license texts", "=".repeat(78))?;
    }
    if named("MIT") {
        writeln!(
            text,
            "\nThe MIT License, below each crate's own copyright line:\n\n{}",
            mit.trim_end()
        )?;
    }
    if named("Apache-2.0") {
        writeln!(
            text,
            "\nThe Apache License, Version 2.0:\n\n{}",
            apache.trim_end()
        )?;
    }
    Ok(text)
}

fn is_license_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_uppercase())
        .unwrap_or_default();
    [
        "LICENSE",
        "LICENCE",
        "COPYING",
        "NOTICE",
        "UNLICENSE",
        "COPYRIGHT",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::{civil_from_days, package_version, wrap};

    #[test]
    fn dates_versions_and_wrapping() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_789), (2026, 12, 2));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert!(!package_version().contains('-'));
        let wrapped = wrap("one two three four five", 10, " ");
        assert!(wrapped.lines().all(|line| line.len() <= 10), "{wrapped}");
    }
}

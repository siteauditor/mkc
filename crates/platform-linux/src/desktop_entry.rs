//! The desktop entry that names mkc to the desktop. xdg-desktop-portal registers a host app's ID
//! only when a desktop file of that name exists, and consent dialogs show its `Name`. It is also
//! mkc's place in the app menu, which opens its settings window, with mkc's icon beside it.

use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::portal::APP_ID;

/// Where the entry lives: `$XDG_DATA_HOME/applications/<app ID>.desktop`.
pub fn path() -> Result<PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) if Path::new(&dir).is_absolute() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
            .join(".local")
            .join("share"),
    };
    Ok(data.join("applications").join(format!("{APP_ID}.desktop")))
}

/// Whether an entry exists: this user's, or a package's.
pub fn is_installed() -> bool {
    is_own() || system_entry().is_some()
}

/// Whether this user has an entry of their own, as `install --user` writes for a downloaded
/// mkc.
pub fn is_own() -> bool {
    path().is_ok_and(|path| path.exists())
}

/// The entry a package installed, in one of `$XDG_DATA_DIRS`.
pub fn system_entry() -> Option<PathBuf> {
    let dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
    system_entry_in(&dirs)
}

fn system_entry_in(dirs: &str) -> Option<PathBuf> {
    dirs.split(':')
        .filter(|dir| Path::new(dir).is_absolute())
        .map(|dir| {
            Path::new(dir)
                .join("applications")
                .join(format!("{APP_ID}.desktop"))
        })
        .find(|entry| entry.exists())
}

/// The icon's sizes, as files under `$XDG_DATA_HOME/icons/hicolor`.
const ICON_SIZES: [u32; 3] = [32, 64, 128];

/// `$XDG_DATA_HOME`, or `~/.local/share`.
fn data_home() -> Result<PathBuf> {
    Ok(match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) if Path::new(&dir).is_absolute() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
            .join(".local")
            .join("share"),
    })
}

/// Where the icon of `size` lives.
fn icon_path(size: u32) -> Result<PathBuf> {
    Ok(data_home()?
        .join("icons")
        .join("hicolor")
        .join(format!("{size}x{size}"))
        .join("apps")
        .join(format!("{APP_ID}.png")))
}

fn create_dir(dir: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

/// Writes the entry, launching `executable`, and its icon, and returns the entry's path.
pub fn install(executable: &Path) -> Result<PathBuf> {
    let path = path()?;
    create_dir(
        path.parent()
            .context("the desktop entry has no directory")?,
    )?;
    fs::write(&path, contents(executable))
        .with_context(|| format!("writing {}", path.display()))?;
    // An icon that cannot be written leaves a generic one: nothing to fail for.
    for size in ICON_SIZES {
        if let Ok(icon) = icon_path(size)
            && let Some(dir) = icon.parent()
            && create_dir(dir).is_ok()
        {
            let _ = fs::write(
                &icon,
                mkc_core::tray::icon_png(mkc_core::tray::Tone::Connected, size),
            );
        }
    }
    Ok(path)
}

/// Deletes the entry and its icon, and returns the entry's path.
pub fn remove() -> Result<PathBuf> {
    for size in ICON_SIZES {
        if let Ok(icon) = icon_path(size) {
            let _ = fs::remove_file(icon);
        }
    }
    let path = path()?;
    match fs::remove_file(&path) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("deleting {}", path.display()))
        }
        _ => Ok(path),
    }
}

/// The entry's text: in the app menu, it opens the settings window.
fn contents(executable: &Path) -> String {
    mkc_core::desktop::entry(&exec_argument(&executable.to_string_lossy()))
}

/// `executable` quoted for an `Exec` line, in this entry or another, such as an autostart entry.
pub fn exec_quote(executable: &Path) -> String {
    exec_argument(&executable.to_string_lossy())
}

/// Quotes a path for `Exec`: the Desktop Entry Specification's argument quoting, then its
/// escaping of string values, with `%` doubled so it is not read as a field code.
fn exec_argument(path: &str) -> String {
    let mut quoted = String::from("\"");
    for c in path.chars() {
        match c {
            '"' | '`' | '$' => {
                quoted.push('\\');
                quoted.push(c);
            }
            // Escaped once for the argument and again for the string value.
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{contents, exec_argument, system_entry_in};

    #[test]
    fn a_packages_entry_is_found_in_the_data_dirs() {
        let root = std::env::temp_dir().join(format!("mkc-entry-test-{}", std::process::id()));
        let (empty, package) = (root.join("empty"), root.join("package"));
        std::fs::create_dir_all(package.join("applications")).unwrap();
        std::fs::create_dir_all(&empty).unwrap();
        let entry = package
            .join("applications")
            .join(format!("{}.desktop", crate::portal::APP_ID));
        std::fs::write(&entry, "[Desktop Entry]\n").unwrap();
        let dirs = format!("relative:{}:{}", empty.display(), package.display());
        assert_eq!(system_entry_in(&dirs), Some(entry));
        assert_eq!(system_entry_in(&empty.display().to_string()), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn exec_paths_are_quoted_and_escaped() {
        assert_eq!(exec_argument("/usr/bin/mkc"), "\"/usr/bin/mkc\"");
        assert_eq!(
            exec_argument("/opt/my apps/50%/m$c"),
            "\"/opt/my apps/50%%/m\\$c\""
        );
        assert_eq!(exec_argument("/a\\b"), "\"/a\\\\\\\\b\"");
    }

    #[test]
    fn entry_names_mkc_and_opens_its_settings() {
        let entry = contents(Path::new("/home/u/mkc"));
        assert!(entry.starts_with("[Desktop Entry]\nType=Application\nName=mkc\n"));
        assert!(entry.contains("\nExec=\"/home/u/mkc\" settings\n"));
        assert!(entry.contains("\nIcon=io.github.siteauditor.mkc\n"));
        assert!(!entry.contains("NoDisplay"));
    }
}

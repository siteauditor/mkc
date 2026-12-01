//! The desktop entry that names mkc to the desktop. xdg-desktop-portal registers a host app's ID
//! only when a desktop file of that name exists, and consent dialogs show its `Name`.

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

/// Whether the entry exists.
pub fn is_installed() -> bool {
    path().is_ok_and(|path| path.exists())
}

/// Writes the entry, launching `executable`, and returns its path.
pub fn install(executable: &Path) -> Result<PathBuf> {
    let path = path()?;
    let dir = path
        .parent()
        .context("the desktop entry has no directory")?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    fs::write(&path, contents(executable))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Deletes the entry and returns its path.
pub fn remove() -> Result<PathBuf> {
    let path = path()?;
    match fs::remove_file(&path) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("deleting {}", path.display()))
        }
        _ => Ok(path),
    }
}

/// The entry's text. It stays out of app menus until mkc has a window to open.
fn contents(executable: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=mkc\n\
         Comment=Share one mouse, keyboard and clipboard across machines\n\
         Exec={}\n\
         Icon=input-mouse\n\
         Terminal=false\n\
         NoDisplay=true\n\
         Categories=Utility;\n",
        exec_argument(&executable.to_string_lossy())
    )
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

    use super::{contents, exec_argument};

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
    fn entry_names_mkc_and_hides_from_menus() {
        let entry = contents(Path::new("/home/u/mkc"));
        assert!(entry.starts_with("[Desktop Entry]\nType=Application\nName=mkc\n"));
        assert!(entry.contains("\nExec=\"/home/u/mkc\"\n"));
        assert!(entry.contains("\nNoDisplay=true\n"));
    }
}

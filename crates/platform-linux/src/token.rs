//! Restore tokens. A portal restore token lets its holder skip the consent dialog, so tokens live
//! in files only their owner can read, under `$XDG_STATE_HOME/mkc`.

use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// One stored restore token, such as the RemoteDesktop session's.
pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    /// The token called `name` in mkc's state directory.
    pub fn new(name: &str) -> Result<Self> {
        Ok(Self::in_dir(&state_dir()?, name))
    }

    fn in_dir(dir: &Path, name: &str) -> Self {
        Self {
            path: dir.join(format!("{name}.token")),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored token, if any. An unreadable file counts as none, and the portal then asks the
    /// user again.
    pub fn load(&self) -> Option<String> {
        let token = fs::read_to_string(&self.path).ok()?;
        let token = token.trim();
        (!token.is_empty()).then(|| token.to_owned())
    }

    /// Replaces the stored token. Tokens are single-use, so every session's new token must be
    /// saved for the next session to skip the dialog.
    pub fn save(&self, token: &str) -> Result<()> {
        let dir = self
            .path
            .parent()
            .context("the token path has no directory")?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        let temp = self.path.with_extension("token.new");
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
            .with_context(|| format!("writing {}", temp.display()))?;
        // `mode` applies only when the file is created; a leftover file keeps its old mode.
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, &self.path).with_context(|| format!("replacing {}", self.path.display()))
    }

    /// Deletes the stored token, so the next session shows the consent dialog again.
    pub fn clear(&self) -> Result<()> {
        match fs::remove_file(&self.path) {
            Err(err) if err.kind() != ErrorKind::NotFound => {
                Err(err).with_context(|| format!("deleting {}", self.path.display()))
            }
            _ => Ok(()),
        }
    }
}

fn state_dir() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if Path::new(&dir).is_absolute() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
            .join(".local")
            .join("state"),
    };
    Ok(base.join("mkc"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::TokenStore;

    #[test]
    fn saves_privately_replaces_and_clears() {
        let dir = std::env::temp_dir().join(format!("mkc-token-test-{}", std::process::id()));
        let store = TokenStore::in_dir(&dir, "remote-desktop");
        assert_eq!(store.load(), None);

        store.save("first").unwrap();
        store.save("second").unwrap();
        assert_eq!(store.load().as_deref(), Some("second"));
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.path()), 0o600);
        assert_eq!(mode(&dir), 0o700);

        store.clear().unwrap();
        store.clear().unwrap();
        assert_eq!(store.load(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

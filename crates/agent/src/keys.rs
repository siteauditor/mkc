//! This machine's device key: made once, then kept where only this user can read it.
//!
//! On Windows the key is also sealed with the user's sign-in (DPAPI), so a copy of the file is
//! useless to another account or PC. A key that an earlier build stored unsealed is sealed and
//! its plain file removed the first time it is loaded.

use std::path::Path;

use anyhow::Result;
use mkc_net::Identity;

/// Loads this machine's key from `path`, making it the first time.
pub fn load_or_create(path: &Path) -> Result<Identity> {
    imp::load_or_create(path)
}

#[cfg(not(windows))]
mod imp {
    use std::path::Path;

    use anyhow::Result;
    use mkc_net::Identity;

    pub fn load_or_create(path: &Path) -> Result<Identity> {
        Identity::load_or_create(path)
    }
}

#[cfg(windows)]
mod imp {
    use std::fs;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};
    use mkc_net::Identity;
    use mkc_platform_windows::dpapi;

    /// Where the sealed key lives, beside the plain file that earlier builds wrote.
    pub fn sealed_path(path: &Path) -> PathBuf {
        path.with_extension("dpapi")
    }

    pub fn load_or_create(path: &Path) -> Result<Identity> {
        let sealed = sealed_path(path);
        match fs::read(&sealed) {
            Ok(bytes) => {
                let der = dpapi::open(&bytes).with_context(|| {
                    format!(
                        "opening the device key {}, which Windows opens only for the user who \
                         made it, on this PC",
                        sealed.display()
                    )
                })?;
                return Identity::from_pkcs8(&der)
                    .with_context(|| format!("the device key in {}", sealed.display()));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("reading {}", sealed.display()));
            }
        }
        let identity = match fs::read(path) {
            Ok(der) => Identity::from_pkcs8(&der)
                .with_context(|| format!("the device key in {}", path.display()))?,
            Err(err) if err.kind() == ErrorKind::NotFound => Identity::generate()?,
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let bytes = dpapi::seal(identity.secret_pkcs8())?;
        mkc_core::files::write_private(&sealed, &bytes)
            .with_context(|| format!("writing {}", sealed.display()))?;
        match fs::remove_file(path) {
            Err(err) if err.kind() != ErrorKind::NotFound => {
                Err(err).with_context(|| format!("removing the unsealed key {}", path.display()))
            }
            _ => Ok(identity),
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::fs;

    use mkc_net::Identity;

    use super::imp::sealed_path;
    use super::load_or_create;

    #[test]
    fn keys_are_sealed_and_earlier_plain_keys_move_into_the_seal() {
        let dir = std::env::temp_dir().join(format!("mkc-keys-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let plain = dir.join("device-key.der");

        // An earlier build's plain key keeps its fingerprint, sealed, and its plain file goes.
        let earlier = Identity::load_or_create(&plain).unwrap();
        let loaded = load_or_create(&plain).unwrap();
        assert_eq!(loaded.fingerprint(), earlier.fingerprint());
        assert!(!plain.exists() && sealed_path(&plain).exists());
        assert_eq!(
            load_or_create(&plain).unwrap().fingerprint(),
            earlier.fingerprint()
        );

        // A first start makes a key and writes it sealed only.
        let fresh = dir.join("fresh").join("device-key.der");
        let made = load_or_create(&fresh).unwrap();
        assert!(!fresh.exists());
        assert_eq!(
            load_or_create(&fresh).unwrap().fingerprint(),
            made.fingerprint()
        );
        fs::remove_dir_all(dir).unwrap();
    }
}

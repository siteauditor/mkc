//! This machine's device key: made once, then kept where only this user can read it.
//!
//! On Windows the key is also sealed with the user's sign-in (DPAPI), so a copy of the file is
//! useless to another account or PC. A key that an earlier build stored unsealed is sealed and
//! its plain file removed the first time it is loaded. mkc run by its service seals its key for
//! the machine instead, in a folder only the system account and administrators can read.

use std::path::Path;

use anyhow::Result;
use mkc_net::Identity;

/// Who a sealed key opens for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seal {
    /// This user, on this PC.
    User,
    /// Any account on this PC that may read the file.
    Machine,
}

/// Loads this machine's key from `path`, making it the first time.
pub fn load_or_create(path: &Path) -> Result<Identity> {
    imp::load_or_create(path, Seal::User)
}

/// Loads the key of mkc run by its service from `path`, making it the first time.
pub fn load_or_create_for_machine(path: &Path) -> Result<Identity> {
    imp::load_or_create(path, Seal::Machine)
}

/// Copies this user's key at `from` to the service's at `to`, sealed for the machine, so the
/// service keeps the identity peers already trust. False when there is nothing to copy, or the
/// service has a key already.
#[cfg(windows)]
pub fn hand_over(from: &Path, to: &Path) -> Result<bool> {
    imp::hand_over(from, to)
}

#[cfg(not(windows))]
mod imp {
    use std::path::Path;

    use anyhow::Result;
    use mkc_net::Identity;

    use super::Seal;

    pub fn load_or_create(path: &Path, _seal: Seal) -> Result<Identity> {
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

    use super::Seal;

    /// Where the sealed key lives, beside the plain file that earlier builds wrote.
    pub fn sealed_path(path: &Path) -> PathBuf {
        path.with_extension("dpapi")
    }

    fn seal(identity: &Identity, seal: Seal) -> Result<Vec<u8>> {
        match seal {
            Seal::User => dpapi::seal(identity.secret_pkcs8()),
            Seal::Machine => dpapi::seal_for_machine(identity.secret_pkcs8()),
        }
    }

    pub fn hand_over(from: &Path, to: &Path) -> Result<bool> {
        let target = sealed_path(to);
        if target.exists() {
            return Ok(false);
        }
        let source = sealed_path(from);
        let bytes = match fs::read(&source) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err).with_context(|| format!("reading {}", source.display())),
        };
        let der = dpapi::open(&bytes)
            .with_context(|| format!("opening this user's device key {}", source.display()))?;
        let identity = Identity::from_pkcs8(&der)
            .with_context(|| format!("the device key in {}", source.display()))?;
        mkc_core::files::write_private(&target, &seal(&identity, Seal::Machine)?)
            .with_context(|| format!("writing {}", target.display()))?;
        Ok(true)
    }

    pub fn load_or_create(path: &Path, scope: Seal) -> Result<Identity> {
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
        let bytes = seal(&identity, scope)?;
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

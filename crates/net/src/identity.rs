//! This device's identity: an Ed25519 key that never leaves the machine, presented in a
//! self-signed certificate made afresh at each start. Peers pin the SHA-256 of the key itself,
//! so a new certificate for the same key keeps every pairing.

use std::fmt;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// The SHA-256 of a device's public key (its DER `SubjectPublicKeyInfo`): what pairing exchanges
/// and the TLS handshake checks. It prints as `SHA256:` and 43 characters of base64, as SSH
/// prints key fingerprints.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fingerprint([u8; 32]);

const PREFIX: &str = "SHA256:";

impl Fingerprint {
    /// The fingerprint of a DER-encoded `SubjectPublicKeyInfo`.
    pub fn of_public_key(spki: &[u8]) -> Self {
        let digest = ring::digest::digest(&ring::digest::SHA256, spki);
        let mut bytes = [0; 32];
        bytes.copy_from_slice(digest.as_ref());
        Self(bytes)
    }

    /// The fingerprint of the key a certificate carries.
    pub fn of_certificate(certificate: &CertificateDer<'_>) -> Result<Self> {
        let certificate = webpki::EndEntityCert::try_from(certificate)
            .map_err(|err| anyhow!("unreadable certificate: {err:?}"))?;
        Ok(Self::of_public_key(
            certificate.subject_public_key_info().as_ref(),
        ))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{PREFIX}{}", base64_encode(&self.0))
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for Fingerprint {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        let Some(encoded) = text.strip_prefix(PREFIX) else {
            bail!("a fingerprint starts with {PREFIX}, as `mkc id` prints it");
        };
        let bytes = base64_decode(encoded).context("a fingerprint's characters are base64")?;
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow!("a fingerprint holds 32 bytes, 43 characters after {PREFIX}"))?;
        Ok(Self(bytes))
    }
}

/// This device's key and the certificate that presents it.
pub struct Identity {
    key: PrivatePkcs8KeyDer<'static>,
    certificate: CertificateDer<'static>,
    fingerprint: Fingerprint,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// A new device key.
    pub fn generate() -> Result<Self> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)
            .context("generating a device key")?;
        Self::from_key(&key)
    }

    /// The identity of a PKCS #8 key, as `load_or_create` stores it.
    pub fn from_pkcs8(der: &[u8]) -> Result<Self> {
        let key = rcgen::KeyPair::try_from(der).context("reading the device key")?;
        Self::from_key(&key)
    }

    fn from_key(key: &rcgen::KeyPair) -> Result<Self> {
        let certificate = rcgen::CertificateParams::new(vec!["mkc".to_owned()])
            .context("describing the device certificate")?
            .self_signed(key)
            .context("signing the device certificate")?
            .der()
            .clone();
        let fingerprint = Fingerprint::of_certificate(&certificate)?;
        Ok(Self {
            key: PrivatePkcs8KeyDer::from(key.serialize_der()),
            certificate,
            fingerprint,
        })
    }

    /// Loads the key stored at `path`, or makes one and stores it there, readable by this user
    /// only.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(der) => Self::from_pkcs8(&der)
                .with_context(|| format!("the device key in {}", path.display())),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let identity = Self::generate()?;
                identity.save(path)?;
                Ok(identity)
            }
            Err(err) => {
                Err(err).with_context(|| format!("reading the device key {}", path.display()))
            }
        }
    }

    fn save(&self, path: &Path) -> Result<()> {
        let dir = path
            .parent()
            .context("the device key's path has no directory")?;
        create_private_dir(dir)?;
        let temporary = path.with_extension("new");
        let mut file = private_file(&temporary)?;
        file.write_all(self.key.secret_pkcs8_der())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("writing {}", temporary.display()))?;
        drop(file);
        fs::rename(&temporary, path)
            .with_context(|| format!("moving the device key into {}", path.display()))
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    pub(crate) fn certificate(&self) -> CertificateDer<'static> {
        self.certificate.clone()
    }

    pub(crate) fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(self.key.clone_key())
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> Result<()> {
    // The user profile's own permissions keep it private on Windows.
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

#[cfg(unix)]
fn private_file(path: &Path) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))
}

#[cfg(not(unix))]
fn private_file(path: &Path) -> Result<fs::File> {
    fs::File::create(path).with_context(|| format!("creating {}", path.display()))
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 without padding.
fn base64_encode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = (u32::from(chunk[0]) << 16)
            | (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        for index in 0..=chunk.len() {
            let sextet = (group >> (18 - 6 * index)) & 63;
            text.push(char::from(ALPHABET[sextet as usize]));
        }
    }
    text
}

/// Decodes standard base64, with or without padding; `None` for anything else, including
/// non-zero leftover bits.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut bytes = Vec::with_capacity(text.len() * 3 / 4);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for character in text.bytes() {
        let value = ALPHABET.iter().position(|&letter| letter == character)?;
        buffer = (buffer << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    (buffer == 0).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::{Fingerprint, Identity, base64_decode, base64_encode};

    #[test]
    fn base64_matches_rfc_4648() {
        for (bytes, text) in [
            (&b""[..], ""),
            (b"f", "Zg"),
            (b"fo", "Zm8"),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg"),
            (b"fooba", "Zm9vYmE"),
            (b"foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(bytes), text);
            assert_eq!(base64_decode(text).as_deref(), Some(bytes));
        }
        assert_eq!(base64_decode("Zm9vYg==").as_deref(), Some(&b"foob"[..]));
        assert_eq!(base64_decode("Zh"), None, "leftover bits must be zero");
        assert_eq!(base64_decode("Z!"), None);
    }

    #[test]
    fn fingerprints_print_and_parse() {
        let fingerprint = Fingerprint::of_public_key(b"key");
        let text = fingerprint.to_string();
        assert!(text.starts_with("SHA256:"));
        assert_eq!(text.len(), "SHA256:".len() + 43);
        assert_eq!(text.parse::<Fingerprint>().unwrap(), fingerprint);
        assert_eq!(
            format!("  {text}\n").parse::<Fingerprint>().unwrap(),
            fingerprint
        );
        assert!("SHA256:abc".parse::<Fingerprint>().is_err());
        assert!(text[7..].parse::<Fingerprint>().is_err());
    }

    #[test]
    fn a_stored_key_keeps_its_fingerprint() {
        let identity = Identity::generate().unwrap();
        let reloaded = Identity::from_pkcs8(identity.key.secret_pkcs8_der()).unwrap();
        assert_eq!(reloaded.fingerprint(), identity.fingerprint());
        assert_ne!(
            Identity::generate().unwrap().fingerprint(),
            identity.fingerprint()
        );
    }

    #[test]
    fn keys_are_stored_privately() {
        let dir = std::env::temp_dir().join(format!("mkc-identity-{}", std::process::id()));
        let path = dir.join("nested").join("device-key.der");
        let created = Identity::load_or_create(&path).unwrap();
        let loaded = Identity::load_or_create(&path).unwrap();
        assert_eq!(created.fingerprint(), loaded.fingerprint());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

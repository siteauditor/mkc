//! Sealing secrets with Windows' data protection (DPAPI): only this user, signed in on this PC,
//! can open them again, so a copy of the file is useless to another account or machine.

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    CryptUnprotectData,
};
use windows::core::w;

/// Mixed into every seal, so that data other programs sealed never opens as mkc's.
const ENTROPY: &[u8] = b"mkc device key, v1";

/// A blob describing `bytes`, which Windows only reads.
fn blob(bytes: &[u8]) -> Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).context("the data is too large to seal")?,
        pbData: bytes.as_ptr().cast_mut(),
    })
}

fn empty() -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    }
}

/// Copies a blob that Windows allocated, then wipes and frees it.
///
/// # Safety
///
/// `blob` must have been filled in by `CryptProtectData` or `CryptUnprotectData`, and must not be
/// used again.
unsafe fn take(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    let len = blob.cbData as usize;
    // SAFETY: Windows filled in a buffer of `cbData` bytes, per the caller.
    let bytes = unsafe { std::slice::from_raw_parts(blob.pbData, len) }.to_vec();
    // SAFETY: as above; the buffer is wiped before it is freed, once, with LocalFree as Windows
    // requires.
    unsafe {
        std::ptr::write_bytes(blob.pbData, 0, len);
        let _ = LocalFree(Some(HLOCAL(blob.pbData.cast())));
    }
    bytes
}

/// Seals `secret` for this user on this PC.
pub fn seal(secret: &[u8]) -> Result<Vec<u8>> {
    seal_with(secret, CRYPTPROTECT_UI_FORBIDDEN)
}

/// Seals `secret` for any account on this PC: only the file's access list keeps it private. mkc
/// run by its service keeps its key so, where only the system account and administrators read
/// it, so that `mkc install --system`, run by an administrator, can hand the key over.
pub fn seal_for_machine(secret: &[u8]) -> Result<Vec<u8>> {
    seal_with(
        secret,
        CRYPTPROTECT_UI_FORBIDDEN | CRYPTPROTECT_LOCAL_MACHINE,
    )
}

fn seal_with(secret: &[u8], flags: u32) -> Result<Vec<u8>> {
    let (input, entropy) = (blob(secret)?, blob(ENTROPY)?);
    let mut output = empty();
    // SAFETY: the input blobs describe live buffers that outlast the call; Windows allocates
    // `output`.
    unsafe {
        CryptProtectData(
            &input,
            w!("mkc device key"),
            Some(&entropy),
            None,
            None,
            flags,
            &mut output,
        )
    }
    .context("sealing with Windows data protection")?;
    // SAFETY: `output` was filled in by CryptProtectData and is not used again.
    Ok(unsafe { take(output) })
}

/// Opens what [`seal`] sealed, for the same user on the same PC, or what [`seal_for_machine`]
/// sealed, on the same PC.
pub fn open(sealed: &[u8]) -> Result<Vec<u8>> {
    let (input, entropy) = (blob(sealed)?, blob(ENTROPY)?);
    let mut output = empty();
    // SAFETY: as in `seal`.
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .context("opening with Windows data protection")?;
    // SAFETY: `output` was filled in by CryptUnprotectData and is not used again.
    Ok(unsafe { take(output) })
}

#[cfg(test)]
mod tests {
    use super::{open, seal};

    #[test]
    fn sealed_secrets_open_only_unchanged() {
        let secret = b"a device key".to_vec();
        let sealed = seal(&secret).unwrap();
        assert!(!sealed.windows(secret.len()).any(|part| part == secret));
        assert_eq!(open(&sealed).unwrap(), secret);

        let mut tampered = sealed.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert!(open(&tampered).is_err());
    }
}

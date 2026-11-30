//! Access control for mkc's local endpoints: the signed-in user's identity, and a security
//! descriptor that lets that user, and nobody else, open an endpoint.
//!
//! A named pipe's default access list lets everyone read it, so mkc's pipe states its own.

use std::ffi::c_void;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{BOOL, HSTRING, PWSTR};

/// The signed-in user's security identifier, as text such as `S-1-5-21-…`.
pub fn user_sid() -> Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: `token` is a live HANDLE for the call to fill in.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .context("opening this process's token")?;
    let mut size = 0u32;
    // SAFETY: a null buffer asks only for the size needed; the expected failure is ignored.
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut size) };
    // A buffer of u64s keeps TOKEN_USER and the SID that follows it aligned.
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    // SAFETY: the buffer holds at least `size` bytes.
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        )
    };
    // SAFETY: the token came from OpenProcessToken and is closed once.
    let _ = unsafe { CloseHandle(token) };
    read.context("reading the user from this process's token")?;
    // SAFETY: GetTokenInformation wrote a TOKEN_USER at the start of the aligned buffer, and its
    // SID points into the same buffer, which lives until the end of this function.
    let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text = PWSTR::null();
    // SAFETY: `sid` is valid as above; Windows allocates `text`, freed below with LocalFree.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.context("writing the user's SID")?;
    // SAFETY: `text` is a NUL-terminated string from ConvertSidToStringSidW.
    let converted = unsafe { text.to_string() };
    // SAFETY: `text` was allocated by Windows with LocalAlloc and is freed once.
    let _ = unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    Ok(converted?)
}

/// Security attributes that grant the current user full access, and nobody else any.
pub struct PipeSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
    attributes: Box<SECURITY_ATTRIBUTES>,
}

// SAFETY: the descriptor and attributes are memory this value owns alone; nothing writes them
// after creation, and Windows only reads them.
unsafe impl Send for PipeSecurity {}
// SAFETY: as above; shared access only ever reads.
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    /// Attributes whose access list holds one entry: full access for the signed-in user.
    pub fn current_user() -> Result<Self> {
        let sddl = HSTRING::from(format!("D:P(A;;GA;;;{})", user_sid()?));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is a valid string; Windows allocates the descriptor, freed on drop.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &sddl,
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .context("building the access list")?;
        let attributes = Box::new(SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: BOOL(0),
        });
        Ok(Self {
            descriptor,
            attributes,
        })
    }

    /// A pointer to the `SECURITY_ATTRIBUTES`, valid while this value lives.
    pub fn attributes(&self) -> *mut c_void {
        (&raw const *self.attributes).cast_mut().cast()
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated by Windows with LocalAlloc and is freed once.
        let _ = unsafe { LocalFree(Some(HLOCAL(self.descriptor.0))) };
    }
}

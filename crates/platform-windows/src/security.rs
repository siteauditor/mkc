//! Access control for mkc's local endpoints and files: who a process or a pipe's client is, and
//! security descriptors that let only the right accounts in.
//!
//! A named pipe's default access list lets everyone read it, so mkc's pipe states its own.

use std::ffi::c_void;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    CheckTokenMembership, DACL_SECURITY_INFORMATION, GetTokenInformation,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, RevertToSelf,
    SECURITY_ATTRIBUTES, SetFileSecurityW, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
    TokenElevation, TokenUser,
};
use windows::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, OpenProcessToken, OpenThreadToken,
};
use windows::core::{BOOL, HSTRING, PWSTR};

/// The system account's SID.
pub const SYSTEM: &str = "S-1-5-18";
/// The local Administrators group's SID.
const ADMINISTRATORS: &str = "S-1-5-32-544";

/// An open token, closed on drop.
struct Token(HANDLE);

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: the handle is a token this module opened, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn own_token() -> Result<Token> {
    let mut token = HANDLE::default();
    // SAFETY: `token` is a live HANDLE for the call to fill in.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .context("opening this process's token")?;
    Ok(Token(token))
}

/// The signed-in user's security identifier, as text such as `S-1-5-21-…`.
pub fn user_sid() -> Result<String> {
    token_user(&own_token()?)
}

/// Whether this process runs as the system account, as mkc run by its service does.
pub fn running_as_system() -> bool {
    user_sid().is_ok_and(|sid| sid == SYSTEM)
}

/// Whether this process runs elevated: as an administrator who accepted the admin prompt.
pub fn is_elevated() -> bool {
    let Ok(token) = own_token() else {
        return false;
    };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0u32;
    // SAFETY: the buffer is a TOKEN_ELEVATION of the stated size.
    let read = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            u32::try_from(size_of::<TOKEN_ELEVATION>()).unwrap_or(0),
            &mut size,
        )
    };
    read.is_ok() && elevation.TokenIsElevated != 0
}

/// The Windows session this process runs in.
pub fn current_session() -> Result<u32> {
    let mut session = 0u32;
    // SAFETY: `session` is written.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &raw mut session) }
        .context("finding this process's session")?;
    Ok(session)
}

/// The SID of the user signed in to `session`, if any. Only the system account may ask.
pub fn session_user_sid(session: u32) -> Option<String> {
    let mut token = HANDLE::default();
    // SAFETY: `token` is written, and closed by `Token`.
    unsafe { WTSQueryUserToken(session, &raw mut token) }.ok()?;
    token_user(&Token(token)).ok()
}

/// Whether the client of the pipe `raw`, an open server handle whose client has sent something
/// already, is the system account or an elevated administrator: one who may change whom mkc
/// trusts when it runs as a service.
pub fn pipe_client_privileged(raw: isize) -> bool {
    let pipe = HANDLE(raw as *mut c_void);
    // SAFETY: the caller's pipe handle is open; this thread impersonates the client until
    // RevertToSelf below, with nothing between that could fail to revert.
    if unsafe { ImpersonateNamedPipeClient(pipe) }.is_err() {
        return false;
    }
    let mut token = HANDLE::default();
    // SAFETY: the thread's own token is asked for; `token` is written and closed by `Token`.
    let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) };
    // SAFETY: the thread impersonates, as above.
    let reverted = unsafe { RevertToSelf() };
    if reverted.is_err() {
        // A thread that kept a client's identity must not run on.
        std::process::abort();
    }
    if opened.is_err() {
        return false;
    }
    let token = Token(token);
    token_user(&token).is_ok_and(|sid| sid == SYSTEM) || is_member(&token, ADMINISTRATORS)
}

/// Whether `token`, an impersonation token, has the group `sid` enabled. A UAC-filtered
/// administrator holds Administrators only to deny, so is not a member here.
fn is_member(token: &Token, sid: &str) -> bool {
    let mut group = PSID::default();
    // SAFETY: the string is valid; Windows allocates the SID, freed below.
    if unsafe { ConvertStringSidToSidW(&HSTRING::from(sid), &raw mut group) }.is_err() {
        return false;
    }
    let mut member = BOOL(0);
    // SAFETY: the token and the SID are valid; `member` is written.
    let checked = unsafe { CheckTokenMembership(Some(token.0), group, &raw mut member) };
    // SAFETY: the SID was allocated by Windows with LocalAlloc and is freed once.
    let _ = unsafe { LocalFree(Some(HLOCAL(group.0))) };
    checked.is_ok() && member.as_bool()
}

/// Gives the folder `dir` an access list of its own, which its files inherit: full access for
/// the system account and administrators, and none for anyone else.
pub fn protect_dir(dir: &Path) -> Result<()> {
    let descriptor = Descriptor::from_sddl("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")?;
    // SAFETY: the path is a valid string; the descriptor lives until the call returns.
    let set = unsafe {
        SetFileSecurityW(
            &HSTRING::from(dir.as_os_str()),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor.0,
        )
    };
    ensure!(
        set.as_bool(),
        "securing {}: {}",
        dir.display(),
        windows::core::Error::from_thread()
    );
    Ok(())
}

/// A security descriptor that Windows allocated, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn from_sddl(sddl: &str) -> Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is a valid string; Windows allocates the descriptor, freed on drop.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .context("building the access list")?;
        Ok(Self(descriptor))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated by Windows with LocalAlloc and is freed once.
        let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// The user a token belongs to, as SID text.
fn token_user(token: &Token) -> Result<String> {
    let token = token.0;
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
    read.context("reading the user from a token")?;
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
        Self::from_sddl(&format!("D:P(A;;GA;;;{})", user_sid()?))
    }

    /// Attributes for the pipe of mkc run by its service: full access for the system account
    /// and administrators, and reading and writing for `user`, the session's signed-in user.
    pub fn system_agent(user: Option<&str>) -> Result<Self> {
        let user = user
            .map(|sid| format!("(A;;GRGW;;;{sid})"))
            .unwrap_or_default();
        Self::from_sddl(&format!("D:P(A;;GA;;;SY)(A;;GA;;;BA){user}"))
    }

    fn from_sddl(sddl: &str) -> Result<Self> {
        let sddl = HSTRING::from(sddl);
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

//! Access control for mkc's local endpoints and files: who a process or a pipe's client is, and
//! security descriptors that let only the right accounts in.
//!
//! A named pipe's default access list lets everyone read it, so mkc's pipe states its own.

use std::ffi::c_void;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree, WIN32_ERROR};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW, GetNamedSecurityInfoW, GetSecurityInfo, ProgressInvokeNever,
    SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT, TreeResetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, CheckTokenMembership, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
    GetTokenInformation, ImpersonateLoggedOnUser, OBJECT_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    RevertToSelf, SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation,
    TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
    FILE_GENERIC_READ, FILE_SHARE_NONE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, OPEN_EXISTING,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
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
pub const ADMINISTRATORS: &str = "S-1-5-32-544";
/// TrustedInstaller's SID, which owns Windows' own files.
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// The access list of the service's folder, inherited by everything in it: full access for the
/// system account and administrators. Whoever owns an item gets only to read its access list,
/// so an item someone else made there cannot be opened up again by them.
const SERVICE_DIR_DACL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;RC;;;OW)";
/// How deep `secure_service_dir` looks; mkc's own folder holds files and no folders.
const SERVICE_DIR_DEPTH: usize = 3;
/// How many items `secure_service_dir` looks at; mkc's own folder holds a handful.
const SERVICE_DIR_ITEMS: usize = 200;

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

/// Runs `work` as the user signed in to this process's session, given that user's
/// `AppData\Local`. mkc's service runs its agent as the system account; acting as the user, it
/// reads and writes files with no more rights than the user has, so files a user copies or
/// pastes can neither reach nor replace what only Windows may.
pub fn as_session_user<T>(work: impl FnOnce(&Path) -> T) -> Result<T> {
    /// Reverts to the process's own account when dropped, a panic included.
    struct Revert;
    impl Drop for Revert {
        fn drop(&mut self) {
            // SAFETY: the call takes no arguments.
            if unsafe { RevertToSelf() }.is_err() {
                // A thread that kept a user's identity must not run on.
                std::process::abort();
            }
        }
    }
    let session = current_session()?;
    let mut raw = HANDLE::default();
    // SAFETY: `raw` is written, and closed by `Token`.
    unsafe { WTSQueryUserToken(session, &raw mut raw) }
        .context("finding the user signed in to this session")?;
    let token = Token(raw);
    let folder = crate::folders::local_app_data_of(token.0)?;
    // SAFETY: the token is open; this thread acts as its user until `Revert` drops.
    unsafe { ImpersonateLoggedOnUser(token.0) }.context("acting as the signed-in user")?;
    let _revert = Revert;
    Ok(work(&folder))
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

/// A piece of information about `session`, as Windows keeps it, or `None`.
fn session_info<T>(
    session: u32,
    class: windows::Win32::System::RemoteDesktop::WTS_INFO_CLASS,
    read: impl FnOnce(PWSTR, u32) -> Option<T>,
) -> Option<T> {
    use windows::Win32::System::RemoteDesktop::{WTSFreeMemory, WTSQuerySessionInformationW};
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    // SAFETY: Windows allocates the buffer, read and then freed below with WTSFreeMemory.
    unsafe { WTSQuerySessionInformationW(None, session, class, &raw mut buffer, &raw mut bytes) }
        .ok()?;
    let value = read(buffer, bytes);
    // SAFETY: the buffer came from WTSQuerySessionInformationW and is freed once.
    unsafe { WTSFreeMemory(buffer.0.cast()) };
    value
}

/// The name of the user signed in at the console, if anyone is.
pub fn console_user_name() -> Option<String> {
    use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSUserName};
    // SAFETY: the call takes no pointers.
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    session_info(session, WTSUserName, |buffer, _| {
        // SAFETY: Windows wrote a NUL-terminated user name.
        unsafe { buffer.to_string() }.ok()
    })
    .filter(|name| !name.is_empty())
}

/// Whether this process's session is in use: not one another user switched away from, which
/// runs on unseen in the background.
pub fn session_in_use() -> bool {
    use windows::Win32::System::RemoteDesktop::{WTS_CURRENT_SESSION, WTSActive, WTSConnectState};
    session_info(WTS_CURRENT_SESSION, WTSConnectState, |buffer, bytes| {
        (bytes as usize >= size_of::<i32>())
            // SAFETY: the buffer holds the session's state, a 32-bit number.
            .then(|| unsafe { buffer.0.cast::<i32>().read_unaligned() })
    })
    // Windows that cannot say is taken for in use, as before mkc asked.
    .is_none_or(|state| state == WTSActive.0)
}

/// Whether this process's session shows the lock screen; `None` when Windows cannot say.
pub fn screen_locked() -> Option<bool> {
    use windows::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSINFOEXW, WTSSessionInfoEx,
    };
    session_info(WTS_CURRENT_SESSION, WTSSessionInfoEx, |buffer, bytes| {
        if (bytes as usize) < size_of::<WTSINFOEXW>() {
            return None;
        }
        // SAFETY: Windows wrote a WTSINFOEXW of level 1 into the buffer, as checked by size.
        let info = unsafe { buffer.0.cast::<WTSINFOEXW>().read_unaligned() };
        if info.Level != 1 {
            return None;
        }
        // SAFETY: level 1 is the union's only form.
        let flags = unsafe { info.Data.WTSInfoExLevel1.SessionFlags };
        Some(u32::try_from(flags).ok()? == WTS_SESSIONSTATE_LOCK)
    })
}

/// Locks this session's screen, as Windows+L does.
pub fn lock_screen() -> Result<()> {
    // SAFETY: the call takes no pointers.
    unsafe { windows::Win32::System::Shutdown::LockWorkStation() }.context("locking the screen")
}

/// Runs `executable` with `arguments` as an administrator, once Windows has asked the user.
pub fn run_elevated(executable: &Path, arguments: &str) -> Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    // SAFETY: the strings outlive the call; no window owns the prompt.
    let result = unsafe {
        ShellExecuteW(
            None,
            windows::core::w!("runas"),
            &windows::core::HSTRING::from(executable.as_os_str()),
            &windows::core::HSTRING::from(arguments),
            None,
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute reports success as a value above 32.
    ensure!(
        result.0 as isize > 32,
        "Windows did not start mkc as an administrator; was the question declined?"
    );
    Ok(())
}

/// What [`secure_service_dir`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Secured {
    /// The folder was sound, and is kept with its access list set again.
    Kept,
    /// There was no folder; it was made.
    Created,
    /// The folder was not sound: it was moved to `aside`, for `reason`, and a new one made.
    Replaced { aside: PathBuf, reason: String },
}

/// Makes `dir` the folder of mkc's service: owned by administrators, and open only to the
/// system account and administrators, with everything in it the same.
///
/// A folder anyone else made or changed is not adopted, since the service would trust the
/// settings and key in it: it is moved aside, and a new one made. Users may make folders in
/// `%ProgramData%` before mkc's service ever runs. A link in place of the folder is moved aside
/// the same way, rather than followed.
pub fn secure_service_dir(dir: &Path) -> Result<Secured> {
    let mut outcome = Secured::Created;
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) => match untrusted(dir, &metadata, &trusted_owners(), 0, &mut 0) {
            None => outcome = Secured::Kept,
            Some(reason) => {
                let since = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let name = dir.file_name().context("the folder has no name")?;
                let mut aside_name = name.to_owned();
                aside_name.push(format!(".untrusted-{since}"));
                let aside = dir.with_file_name(aside_name);
                std::fs::rename(dir, &aside).with_context(|| {
                    format!(
                        "{} {reason}, so mkc does not use it, and could not move it aside; \
                         delete it and try again",
                        dir.display()
                    )
                })?;
                outcome = Secured::Replaced { aside, reason };
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("looking at {}", dir.display())),
    }
    if outcome == Secured::Kept {
        reset_tree(dir)?;
    } else {
        create_secured(dir)?;
    }
    Ok(outcome)
}

/// The accounts that may own items in the service's folder: Windows itself, administrators,
/// and the administrator running this, whose items Windows may give their own account.
fn trusted_owners() -> Vec<String> {
    let mut owners = vec![
        SYSTEM.to_owned(),
        ADMINISTRATORS.to_owned(),
        TRUSTED_INSTALLER.to_owned(),
    ];
    if is_elevated()
        && let Ok(sid) = user_sid()
    {
        owners.push(sid);
    }
    owners
}

/// Why `path` and what it holds cannot be trusted, if so: a link, or an owner outside
/// `trusted`.
fn untrusted(
    path: &Path,
    metadata: &std::fs::Metadata,
    trusted: &[String],
    depth: usize,
    seen: &mut usize,
) -> Option<String> {
    *seen += 1;
    if *seen > SERVICE_DIR_ITEMS || depth > SERVICE_DIR_DEPTH {
        return Some("holds more than mkc puts there".to_owned());
    }
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Some(format!("holds a link, {}", path.display()));
    }
    match file_owner(path) {
        Ok(owner) if trusted.contains(&owner) => {}
        Ok(owner) => {
            return Some(format!(
                "holds {}, which the account {owner} made",
                path.display()
            ));
        }
        Err(err) => {
            return Some(format!(
                "holds {}, whose owner is unknown: {err}",
                path.display()
            ));
        }
    }
    if metadata.is_dir() {
        let entries = match std::fs::read_dir(path) {
            Ok(entries) => entries,
            Err(err) => return Some(format!("cannot be listed: {err}")),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => return Some(format!("cannot be listed: {err}")),
            };
            let child = entry.path();
            let metadata = match std::fs::symlink_metadata(&child) {
                Ok(metadata) => metadata,
                Err(err) => return Some(format!("holds {}, unreadable: {err}", child.display())),
            };
            if let Some(reason) = untrusted(&child, &metadata, trusted, depth + 1, seen) {
                return Some(reason);
            }
        }
    }
    None
}

/// The SID of the account that owns the file or folder `path`.
fn file_owner(path: &Path) -> Result<String> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the path is a valid string; Windows allocates the descriptor, which holds the
    // owner's SID, and both are read before the descriptor is freed below.
    let read = unsafe {
        GetNamedSecurityInfoW(
            &windows::core::HSTRING::from(path.as_os_str()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&raw mut owner),
            None,
            None,
            None,
            &raw mut descriptor,
        )
    };
    let sid = win32(read).and_then(|()| sid_text(owner));
    // SAFETY: the descriptor, if any, was allocated by Windows with LocalAlloc and is freed once.
    let _ = unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    sid
}

/// Makes the folder `dir`, owned by administrators, with the service folder's access list.
fn create_secured(dir: &Path) -> Result<()> {
    let create = |sddl: &str| -> Result<()> {
        let descriptor = Descriptor::from_sddl(sddl)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0.0,
            bInheritHandle: false.into(),
        };
        // SAFETY: the path is a valid string, and the attributes and their descriptor outlive
        // the call.
        unsafe {
            CreateDirectoryW(
                &windows::core::HSTRING::from(dir.as_os_str()),
                Some(&raw const attributes),
            )
        }
        .with_context(|| format!("creating {}", dir.display()))
    };
    // An account that cannot name administrators the owner keeps its own ownership, which the
    // access list leaves no rights beyond reading it.
    create(&format!("O:BA{SERVICE_DIR_DACL}")).or_else(|_| create(SERVICE_DIR_DACL))
}

/// Sets the service folder's owner and access list again on `dir` and, inherited, on
/// everything in it, dropping any entries of their own.
fn reset_tree(dir: &Path) -> Result<()> {
    let descriptor = Descriptor::from_sddl(&format!("O:BA{SERVICE_DIR_DACL}"))?;
    let mut present = false.into();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut defaulted = false.into();
    // SAFETY: the descriptor is valid; the DACL pointer points into it, which lives until the
    // end of this function.
    unsafe {
        GetSecurityDescriptorDacl(
            descriptor.0,
            &raw mut present,
            &raw mut dacl,
            &raw mut defaulted,
        )
    }
    .context("reading the access list")?;
    let mut administrators = PSID::default();
    // SAFETY: the string is valid; Windows allocates the SID, freed below.
    unsafe {
        ConvertStringSidToSidW(
            &windows::core::HSTRING::from(ADMINISTRATORS),
            &raw mut administrators,
        )
    }
    .context("naming administrators")?;
    let path = windows::core::HSTRING::from(dir.as_os_str());
    let reset = |information: OBJECT_SECURITY_INFORMATION, owner: Option<PSID>| {
        // SAFETY: the path, SID and DACL are valid for the call; no progress callback is used.
        win32(unsafe {
            TreeResetNamedSecurityInfoW(
                &path,
                SE_FILE_OBJECT,
                information,
                owner,
                None,
                Some(dacl.cast_const()),
                None,
                false,
                None,
                ProgressInvokeNever,
                None,
            )
        })
    };
    let access = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    // The system account may be unable to hand items to administrators; their access list is
    // what matters, and the owner rights it holds are only reading it.
    let result = reset(access | OWNER_SECURITY_INFORMATION, Some(administrators))
        .or_else(|_| reset(access, None))
        .with_context(|| format!("securing {}", dir.display()));
    // SAFETY: the SID was allocated by Windows with LocalAlloc and is freed once.
    let _ = unsafe { LocalFree(Some(HLOCAL(administrators.0))) };
    result
}

fn win32(code: WIN32_ERROR) -> Result<()> {
    if code.0 == 0 {
        Ok(())
    } else {
        Err(anyhow!(windows::core::Error::from(code.to_hresult())))
    }
}

/// Opens the client end of the local pipe `name`, overlapped, to read and write. It asks for no
/// right to make instances of the pipe, which mkc's service does not grant users, and lets the
/// server learn only who the client is, not act as them.
pub fn open_pipe_client(name: &str) -> std::io::Result<OwnedHandle> {
    // SAFETY: the name is a valid string; the handle returned is owned by the caller.
    let handle = unsafe {
        CreateFileW(
            &windows::core::HSTRING::from(name),
            FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
    }
    .map_err(|err| win32_io_error(&err))?;
    // SAFETY: CreateFileW returned a valid handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

/// A Windows error as the I/O error Rust's own calls give: with the Win32 code, such as 2 for a
/// file not found, rather than the HRESULT that wraps it, which callers do not look for.
fn win32_io_error(err: &windows::core::Error) -> std::io::Error {
    let code = err.code().0;
    // FACILITY_WIN32 HRESULTs carry the Win32 code in their low 16 bits.
    if (code as u32) & 0xFFFF_0000 == 0x8007_0000 {
        std::io::Error::from_raw_os_error(code & 0xFFFF)
    } else {
        std::io::Error::from_raw_os_error(code)
    }
}

/// The SID of the account that made the pipe whose handle is `raw`: the server, as long as
/// nobody else may make instances of it.
pub fn pipe_owner(raw: isize) -> Option<String> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the caller's handle is open; Windows allocates the descriptor, which holds the
    // owner's SID, and both are read before the descriptor is freed below.
    let read = unsafe {
        GetSecurityInfo(
            HANDLE(raw as *mut c_void),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&raw mut owner),
            None,
            None,
            None,
            Some(&raw mut descriptor),
        )
    };
    let sid = win32(read).and_then(|()| sid_text(owner)).ok();
    // SAFETY: the descriptor, if any, was allocated by Windows with LocalAlloc and is freed once.
    let _ = unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    sid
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
    sid_text(sid)
}

/// A SID as text such as `S-1-5-18`.
fn sid_text(sid: PSID) -> Result<String> {
    ensure!(!sid.0.is_null(), "no SID");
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
    /// Attributes whose access list gives full access to the signed-in user, and to the
    /// system account, whose service asks a user's own mkc to give way to it.
    pub fn current_user() -> Result<Self> {
        Self::from_sddl(&format!("D:P(A;;GA;;;{})(A;;GA;;;SY)", user_sid()?))
    }

    /// Attributes for the pipe of mkc run by its service: full access for the system account
    /// and administrators, and reading and writing for `user`, the session's signed-in user.
    pub fn system_agent(user: Option<&str>) -> Result<Self> {
        let user = user
            // Reading and writing, without FILE_CREATE_PIPE_INSTANCE: the user may not serve
            // clients in the service's place.
            .map(|sid| format!("(A;;0x12019b;;;{sid})"))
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

#[cfg(test)]
mod tests {
    use super::{
        PipeSecurity, Secured, open_pipe_client, pipe_owner, screen_locked, secure_service_dir,
        session_in_use, user_sid,
    };

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("mkc-{name}-{}", std::process::id()))
    }

    #[test]
    fn a_new_service_folder_is_made_and_a_sound_one_kept() {
        let dir = scratch("secure");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(secure_service_dir(&dir).unwrap(), Secured::Created);
        std::fs::write(dir.join("config.toml"), "name = \"x\"\n").unwrap();
        assert_eq!(secure_service_dir(&dir).unwrap(), Secured::Kept);
        assert!(dir.join("config.toml").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_link_in_place_of_the_service_folder_is_set_aside() {
        let target = scratch("target");
        let dir = scratch("junction");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&target).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&dir)
            .arg(&target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        match secure_service_dir(&dir).unwrap() {
            Secured::Replaced { aside, reason } => {
                assert!(reason.contains("link"), "{reason}");
                // The junction moved aside, not what it points to.
                assert!(target.exists());
                let _ = std::fs::remove_dir(aside);
            }
            other => panic!("a junction was adopted: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&target);
    }

    #[tokio::test]
    async fn a_pipe_tells_who_made_it() {
        use std::os::windows::io::AsRawHandle;
        let name = format!(r"\\.\pipe\mkc-test-{}", std::process::id());
        let security = PipeSecurity::current_user().unwrap();
        let mut options = tokio::net::windows::named_pipe::ServerOptions::new();
        options.first_pipe_instance(true);
        // SAFETY: the attributes outlive the call, and Windows copies them.
        let _server =
            unsafe { options.create_with_security_attributes_raw(&name, security.attributes()) }
                .unwrap();
        let client = open_pipe_client(&name).unwrap();
        let owner = pipe_owner(client.as_raw_handle() as isize);
        let me = user_sid().unwrap();
        // An elevated administrator's objects belong to Administrators.
        assert!(
            owner.as_deref() == Some(me.as_str())
                || owner.as_deref() == Some(super::ADMINISTRATORS),
            "{owner:?}, not {me}"
        );
    }

    #[test]
    fn a_missing_pipe_reads_as_not_found() {
        let err = open_pipe_client(r"\\.\pipe\mkc-no-such-pipe").unwrap_err();
        assert_eq!(err.raw_os_error(), Some(2), "{err}");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn the_session_can_be_asked_about() {
        // CI's runners may run without a desktop: what matters is that asking works.
        let _ = session_in_use();
        let _ = screen_locked();
    }
}

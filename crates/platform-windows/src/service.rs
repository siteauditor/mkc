//! mkc's Windows service, which `mkc install --system` sets up. It runs as the system account in
//! session 0, where nothing can be seen or typed into, and starts mkc as the system account in
//! the session at the console. There mkc reaches the lock screen, the sign-in screen and admin
//! prompts, which no program of the signed-in user can.
//!
//! This module holds the Windows side: the service's control loop, registering and removing the
//! service, and starting processes in a session as the system account or as its signed-in user.

use std::ffi::c_void;
use std::io::{PipeReader, PipeWriter};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityIdentification, SetTokenInformation, TOKEN_ACCESS_MASK,
    TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_QUERY, TokenPrimary, TokenSessionId,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
    RegisterServiceCtrlHandlerExW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
    SC_MANAGER_CONNECT, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
    SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW,
    SERVICE_QUERY_STATUS, SERVICE_REQUIRED_PRIVILEGES_INFOW, SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

/// The service's name, as `sc` and the Services console know it.
pub const NAME: &str = "mkc";
const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
const ERROR_SERVICE_ALREADY_RUNNING: u32 = 1056;
const ERROR_SERVICE_DOES_NOT_EXIST: u32 = 1060;
const ERROR_SERVICE_NOT_ACTIVE: u32 = 1062;
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const DELETE: u32 = 0x0001_0000;
/// No session is at the console, as for a moment while sessions switch.
const NO_SESSION: u32 = u32::MAX;

/// What Windows asks of the running service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Stop, as `sc stop mkc` or shutting down asks.
    Stop,
    /// Something happened to a session.
    Session(SessionEvent),
}

/// A session event, as `WM_WTSSESSION_CHANGE` names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    ConsoleConnect,
    ConsoleDisconnect,
    Logon,
    Logoff,
    Lock,
    Unlock,
    Other(u32),
}

impl SessionEvent {
    fn from_code(code: u32) -> Self {
        match code {
            1 => Self::ConsoleConnect,
            2 => Self::ConsoleDisconnect,
            5 => Self::Logon,
            6 => Self::Logoff,
            7 => Self::Lock,
            8 => Self::Unlock,
            other => Self::Other(other),
        }
    }
}

/// The running service, as its body sees it.
pub struct Service {
    handle: SERVICE_STATUS_HANDLE,
    /// What Windows asks, in order.
    pub controls: Receiver<Control>,
}

impl Service {
    /// Tells Windows the service is running and takes stop and session events.
    pub fn running(&self) {
        report(self.handle, SERVICE_RUNNING, Duration::ZERO);
    }

    /// Tells Windows the service is stopping, and may take up to `wait` more.
    pub fn stopping(&self, wait: Duration) {
        report(self.handle, SERVICE_STOP_PENDING, wait);
    }
}

fn report(handle: SERVICE_STATUS_HANDLE, state: SERVICE_STATUS_CURRENT_STATE, wait: Duration) {
    let accepted = if state == SERVICE_RUNNING {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
    } else {
        0
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: u32::try_from(wait.as_millis()).unwrap_or(u32::MAX),
    };
    // SAFETY: the handle came from RegisterServiceCtrlHandlerExW; the status is only read.
    let _ = unsafe { SetServiceStatus(handle, &raw const status) };
}

/// Whether `err` carries the Win32 error `code`.
fn is(err: &windows::core::Error, code: u32) -> bool {
    err.code() == windows::core::HRESULT::from_win32(code)
}

type Body = Box<dyn Fn(Service) + Send + Sync>;

static BODY: OnceLock<Body> = OnceLock::new();
static CONTROLS: Mutex<Option<Sender<Control>>> = Mutex::new(None);

/// Runs `body` as the service, once Windows starts it; returns when the service has stopped.
/// Only the Service Control Manager may call this successfully.
pub fn run(body: impl Fn(Service) + Send + Sync + 'static) -> Result<()> {
    BODY.set(Box::new(body))
        .map_err(|_| anyhow!("the service runs once per process"))?;
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(w!("mkc").as_ptr().cast_mut()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends with a null entry and outlives the call, which returns only when
    // the service has stopped.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .context("reaching the Service Control Manager: `mkc service` runs only as a service")
}

unsafe extern "system" fn service_main(_count: u32, _arguments: *mut PWSTR) {
    let (sender, controls) = mpsc::channel();
    *CONTROLS.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender);
    // SAFETY: the name is a static string; the handler is a plain function.
    let Ok(handle) = (unsafe { RegisterServiceCtrlHandlerExW(w!("mkc"), Some(handler), None) })
    else {
        return;
    };
    report(handle, SERVICE_START_PENDING, Duration::from_secs(10));
    if let Some(body) = BODY.get() {
        body(Service { handle, controls });
    }
    report(handle, SERVICE_STOPPED, Duration::ZERO);
}

unsafe extern "system" fn handler(
    control: u32,
    event: u32,
    _data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    let control = match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => Control::Stop,
        SERVICE_CONTROL_SESSIONCHANGE => Control::Session(SessionEvent::from_code(event)),
        SERVICE_CONTROL_INTERROGATE => return 0,
        _ => return ERROR_CALL_NOT_IMPLEMENTED,
    };
    if let Some(sender) = CONTROLS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        let _ = sender.send(control);
    }
    0
}

/// The session at the console, if any.
pub fn console_session() -> Option<u32> {
    // SAFETY: the call takes no pointers.
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    (session != NO_SESSION).then_some(session)
}

/// A process mkc started, until dropped.
pub struct Child {
    process: HANDLE,
    pub pid: u32,
}

// SAFETY: a process handle is valid on any thread of the process that holds it.
unsafe impl Send for Child {}
// SAFETY: waiting on, querying and ending a process are safe from several threads at once; the
// handle itself never changes.
unsafe impl Sync for Child {}

impl Child {
    /// Whether it ended within `timeout`.
    pub fn wait(&self, timeout: Duration) -> bool {
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: the handle is open while `self` lives.
        unsafe { WaitForSingleObject(self.process, millis) == WAIT_OBJECT_0 }
    }

    /// Its exit code, once it has ended.
    pub fn exit_code(&self) -> Option<u32> {
        let mut code = 0u32;
        // SAFETY: as above; `code` is written.
        unsafe { GetExitCodeProcess(self.process, &raw mut code) }.ok()?;
        // 259 is STILL_ACTIVE.
        (code != 259).then_some(code)
    }

    /// Ends it at once.
    pub fn kill(&self) {
        // SAFETY: as above.
        let _ = unsafe { TerminateProcess(self.process, 1) };
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateProcessAsUserW and is closed once.
        let _ = unsafe { CloseHandle(self.process) };
    }
}

/// An open token, closed on drop.
struct Token(HANDLE);

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: the handle is a token this module opened, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Starts `executable` with `arguments` as the system account, in `session`, on its default
/// desktop. Only a process of the system account may.
pub fn start_as_system(session: u32, executable: &Path, arguments: &str) -> Result<Child> {
    let mut own = HANDLE::default();
    // SAFETY: `own` is written; the token is closed by `Token`.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE
                | TOKEN_QUERY
                | TOKEN_ASSIGN_PRIMARY
                | TOKEN_ADJUST_DEFAULT
                | TOKEN_ADJUST_SESSIONID,
            &raw mut own,
        )
    }
    .context("opening the service's token")?;
    let own = Token(own);
    let mut primary = HANDLE::default();
    // SAFETY: `own` is open; `primary` is written and closed by `Token`.
    unsafe {
        DuplicateTokenEx(
            own.0,
            TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
            None,
            SecurityIdentification,
            TokenPrimary,
            &raw mut primary,
        )
    }
    .context("copying the service's token")?;
    let primary = Token(primary);
    // SAFETY: the value is a u32 of the stated size. Moving a token to another session takes the
    // system account's TCB privilege.
    unsafe {
        SetTokenInformation(
            primary.0,
            TokenSessionId,
            (&raw const session).cast(),
            u32::try_from(size_of::<u32>()).unwrap_or(4),
        )
    }
    .with_context(|| format!("moving the token to session {session}"))?;
    start_with(&primary, None, executable, arguments, None)
}

/// Starts `executable` with `arguments` as the user signed in to `session`, with that user's
/// environment, as Explorer would.
pub fn start_as_user(session: u32, executable: &Path, arguments: &str) -> Result<Child> {
    let mut token = HANDLE::default();
    // SAFETY: `token` is written and closed by `Token`. Only the system account may ask.
    unsafe { WTSQueryUserToken(session, &raw mut token) }
        .with_context(|| format!("finding the user signed in to session {session}"))?;
    let token = Token(token);
    let mut environment: *mut c_void = std::ptr::null_mut();
    // SAFETY: `environment` is written, and destroyed below once the process has started.
    unsafe { CreateEnvironmentBlock(&raw mut environment, Some(token.0), false) }
        .context("making the user's environment")?;
    let started = start_with(&token, Some(environment), executable, arguments, None);
    // SAFETY: the block came from CreateEnvironmentBlock; the new process has its own copy.
    let _ = unsafe { DestroyEnvironmentBlock(environment) };
    started
}

/// Starts `executable` like [`start_as_user`], with its standard input and output connected to
/// the pipes returned: what is written to the writer, it reads, and what it writes comes out of
/// the reader. It inherits those two pipe ends and no other handle of this process.
pub fn start_as_user_piped(
    session: u32,
    executable: &Path,
    arguments: &str,
) -> Result<(Child, PipeWriter, PipeReader)> {
    let mut token = HANDLE::default();
    // SAFETY: `token` is written and closed by `Token`. Only the system account may ask.
    unsafe { WTSQueryUserToken(session, &raw mut token) }
        .with_context(|| format!("finding the user signed in to session {session}"))?;
    let token = Token(token);
    let (child_input, to_child) = std::io::pipe().context("making a pipe")?;
    let (from_child, child_output) = std::io::pipe().context("making a pipe")?;
    let (child_input, child_output) = (
        OwnedHandle::from(child_input),
        OwnedHandle::from(child_output),
    );
    for end in [&child_input, &child_output] {
        // SAFETY: the handle is open; only its inheritance changes.
        unsafe {
            SetHandleInformation(
                HANDLE(end.as_raw_handle()),
                HANDLE_FLAG_INHERIT.0,
                HANDLE_FLAG_INHERIT,
            )
        }
        .context("letting the helper inherit its pipe")?;
    }
    let mut environment: *mut c_void = std::ptr::null_mut();
    // SAFETY: `environment` is written, and destroyed below once the process has started.
    unsafe { CreateEnvironmentBlock(&raw mut environment, Some(token.0), false) }
        .context("making the user's environment")?;
    let started = start_with(
        &token,
        Some(environment),
        executable,
        arguments,
        Some([
            HANDLE(child_input.as_raw_handle()),
            HANDLE(child_output.as_raw_handle()),
        ]),
    );
    // SAFETY: the block came from CreateEnvironmentBlock; the new process has its own copy.
    let _ = unsafe { DestroyEnvironmentBlock(environment) };
    // The child holds its own ends now; with these closed, a pipe breaks when the child ends.
    drop((child_input, child_output));
    Ok((started?, to_child, from_child))
}

/// Starts the process. With `stdio`, its standard input and output, it inherits those two
/// handles alone.
fn start_with(
    token: &Token,
    environment: Option<*mut c_void>,
    executable: &Path,
    arguments: &str,
    stdio: Option<[HANDLE; 2]>,
) -> Result<Child> {
    let application = HSTRING::from(executable.as_os_str());
    let mut command: Vec<u16> = format!("\"{}\" {arguments}", executable.display())
        .encode_utf16()
        .chain([0])
        .collect();
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain([0]).collect();
    let mut startup = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: u32::try_from(size_of::<STARTUPINFOW>()).unwrap_or(0),
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        },
        ..Default::default()
    };
    // The attribute list naming the handles to inherit, as pointer-aligned memory.
    let mut list_memory: Vec<usize> = Vec::new();
    let mut flags = CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT;
    if let Some(handles) = &stdio {
        let mut size = 0usize;
        // SAFETY: asking for the size only; the call fails, as documented, and writes `size`.
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &raw mut size) };
        list_memory = vec![0; size.div_ceil(size_of::<usize>())];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(list_memory.as_mut_ptr().cast());
        // SAFETY: the memory holds `size` bytes and outlives the list, deleted below.
        unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &raw mut size) }
            .context("making the list of handles to inherit")?;
        // SAFETY: the handles' array outlives the list's use in CreateProcessAsUserW.
        unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast()),
                size_of_val(handles),
                None,
                None,
            )
        }
        .context("naming the handles to inherit")?;
        startup.lpAttributeList = list;
        startup.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap_or(0);
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = handles[0];
        startup.StartupInfo.hStdOutput = handles[1];
        flags |= EXTENDED_STARTUPINFO_PRESENT;
    }
    let mut started = PROCESS_INFORMATION::default();
    // SAFETY: every string is NUL-terminated and outlives the call; the command line is
    // writable, as the call requires; the attribute list, if any, is initialized; `started` is
    // written.
    let created = unsafe {
        CreateProcessAsUserW(
            Some(token.0),
            &application,
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            stdio.is_some(),
            flags,
            environment.map(|block| block.cast_const()),
            PCWSTR::null(),
            &raw const startup.StartupInfo,
            &raw mut started,
        )
    };
    if stdio.is_some() {
        // SAFETY: the list was initialized above and is deleted once.
        unsafe { DeleteProcThreadAttributeList(startup.lpAttributeList) };
    }
    drop(list_memory);
    created.with_context(|| format!("starting {}", executable.display()))?;
    // SAFETY: the thread handle is not needed and is closed once.
    let _ = unsafe { CloseHandle(started.hThread) };
    Ok(Child {
        process: started.hProcess,
        pid: started.dwProcessId,
    })
}

/// A handle to the Service Control Manager or a service, closed on drop.
struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenSCManagerW, OpenServiceW or CreateServiceW.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager(access: u32) -> Result<Handle> {
    // SAFETY: null names mean this machine's active database.
    unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }
        .map(Handle)
        .context("opening the Service Control Manager")
}

fn open(access: u32) -> Result<Option<Handle>> {
    let manager = manager(SC_MANAGER_CONNECT)?;
    // SAFETY: the name is a static string.
    match unsafe { OpenServiceW(manager.0, w!("mkc"), access) } {
        Ok(service) => Ok(Some(Handle(service))),
        Err(err) if is(&err, ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
        Err(err) => Err(anyhow!(err).context("opening the mkc service")),
    }
}

/// Whether the service is installed; anyone may ask.
pub fn installed() -> bool {
    open(SERVICE_QUERY_STATUS).ok().flatten().is_some()
}

/// Whether the installed service is running.
pub fn running() -> Result<bool> {
    let Some(service) = open(SERVICE_QUERY_STATUS)? else {
        return Ok(false);
    };
    Ok(state(&service)? == SERVICE_RUNNING)
}

fn state(service: &Handle) -> Result<SERVICE_STATUS_CURRENT_STATE> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: the handle is open; `status` is written.
    unsafe { QueryServiceStatus(service.0, &raw mut status) }
        .context("asking how the mkc service is")?;
    Ok(status.dwCurrentState)
}

/// Registers the service to run `command` as the system account from boot, or updates it.
/// Windows starts it again whenever it fails. Takes an administrator.
pub fn install(command: &str, display_name: &str, description: &str) -> Result<()> {
    let manager = manager(SC_MANAGER_ALL_ACCESS)?;
    let command = HSTRING::from(command);
    let display = HSTRING::from(display_name);
    // SAFETY: the strings outlive the calls; a null account means the system account.
    let service = match unsafe { OpenServiceW(manager.0, w!("mkc"), SERVICE_ALL_ACCESS) } {
        Ok(service) => {
            let service = Handle(service);
            // SAFETY: as above.
            unsafe {
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    &command,
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    &display,
                )
            }
            .context("updating the mkc service")?;
            service
        }
        // SAFETY: as above.
        Err(_) => unsafe {
            CreateServiceW(
                manager.0,
                w!("mkc"),
                &display,
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                &command,
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
        }
        .map(Handle)
        .context("creating the mkc service")?,
    };
    let mut text: Vec<u16> = description.encode_utf16().chain([0]).collect();
    let described = SERVICE_DESCRIPTIONW {
        lpDescription: PWSTR(text.as_mut_ptr()),
    };
    // SAFETY: the structure and its string outlive the call.
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_DESCRIPTION,
            Some((&raw const described).cast()),
        )
    }
    .context("describing the mkc service")?;
    let mut actions = [SC_ACTION {
        Type: SC_ACTION_RESTART,
        Delay: 5_000,
    }; 3];
    let failure = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86_400,
        cActions: 3,
        lpsaActions: actions.as_mut_ptr(),
        ..Default::default()
    };
    // SAFETY: as above.
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some((&raw const failure).cast()),
        )
    }
    .context("having Windows restart the mkc service when it fails")?;
    // The system account's other privileges, such as debugging any process or reading any
    // file, are left out of the service and the mkc it starts, which reads from the network.
    let mut privileges: Vec<u16> = REQUIRED_PRIVILEGES
        .iter()
        .flat_map(|name| name.encode_utf16().chain([0]))
        .chain([0])
        .collect();
    let required = SERVICE_REQUIRED_PRIVILEGES_INFOW {
        pmszRequiredPrivileges: PWSTR(privileges.as_mut_ptr()),
    };
    // SAFETY: the structure and its list outlive the call.
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
            Some((&raw const required).cast()),
        )
    }
    .context("limiting the mkc service's privileges")?;
    Ok(())
}

/// The privileges the service keeps:
/// - `SeTcbPrivilege` to find the signed-in user's token and move a token into their session;
/// - `SeAssignPrimaryTokenPrivilege` and `SeIncreaseQuotaPrivilege` to start mkc and its
///   settings window with such tokens;
/// - `SeChangeNotifyPrivilege`, which every process has, to pass through folders.
const REQUIRED_PRIVILEGES: [&str; 4] = [
    "SeTcbPrivilege",
    "SeAssignPrimaryTokenPrivilege",
    "SeIncreaseQuotaPrivilege",
    "SeChangeNotifyPrivilege",
];

/// Starts the installed service.
pub fn start() -> Result<()> {
    let service = open(SERVICE_ALL_ACCESS)?.context("the mkc service is not installed")?;
    // SAFETY: the handle is open; no arguments are passed.
    match unsafe { StartServiceW(service.0, None) } {
        Ok(()) => Ok(()),
        Err(err) if is(&err, ERROR_SERVICE_ALREADY_RUNNING) => Ok(()),
        Err(err) => Err(anyhow!(err).context("starting the mkc service")),
    }
}

/// Stops the service, if it runs, and waits up to `patience` until it has.
pub fn stop(patience: Duration) -> Result<()> {
    let Some(service) = open(SERVICE_ALL_ACCESS)? else {
        return Ok(());
    };
    let mut status = SERVICE_STATUS::default();
    // SAFETY: the handle is open; `status` is written.
    match unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &raw mut status) } {
        Ok(()) => {}
        Err(err) if is(&err, ERROR_SERVICE_NOT_ACTIVE) => return Ok(()),
        Err(err) => return Err(anyhow!(err).context("stopping the mkc service")),
    }
    let deadline = Instant::now() + patience;
    while state(&service)? != SERVICE_STOPPED {
        if Instant::now() >= deadline {
            bail!(
                "the mkc service did not stop within {} s",
                patience.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Removes the service, once stopped; false if it was not installed.
pub fn remove() -> Result<bool> {
    let Some(service) = open(SERVICE_ALL_ACCESS | DELETE)? else {
        return Ok(false);
    };
    // SAFETY: the handle is open.
    unsafe { DeleteService(service.0) }.context("removing the mkc service")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::SessionEvent;

    #[test]
    fn session_events_read_by_their_codes() {
        assert_eq!(SessionEvent::from_code(5), SessionEvent::Logon);
        assert_eq!(SessionEvent::from_code(2), SessionEvent::ConsoleDisconnect);
        assert_eq!(SessionEvent::from_code(99), SessionEvent::Other(99));
    }
}

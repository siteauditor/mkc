//! `mkc probe` on Windows: the OS build, this process's session and privileges, and the displays.

use mkc_core::probe::{Report, Section, Status};
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_INFORMATION_CLASS,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenElevation, TokenIntegrityLevel, TokenUIAccess,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetUserObjectInformationW,
    OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::SystemInformation::{
    IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64, OSVERSIONINFOW,
};
use windows::Win32::System::SystemServices::{
    SECURITY_MANDATORY_HIGH_RID, SECURITY_MANDATORY_LOW_RID, SECURITY_MANDATORY_MEDIUM_RID,
    SECURITY_MANDATORY_SYSTEM_RID,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, IsWow64Process2, OpenProcessToken,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, MONITORINFOF_PRIMARY, SM_REMOTESESSION,
};
use windows::core::BOOL;

/// Gathers the report. Every check records its own failure in the report instead of failing the
/// probe, so one refused call never hides the rest.
pub fn probe() -> Report {
    // Monitor rectangles in physical pixels and true per-monitor DPI need Per-Monitor V2
    // awareness. The agent will declare it in its manifest; the probe sets it at run time.
    // SAFETY: the call takes no pointers, and it fails harmlessly if awareness is already set.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    let mut report = Report::default();
    system(report.section("System"));
    session(report.section("Session"));
    displays(report.section("Displays"));
    report
}

fn system(section: &mut Section) {
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: info is a live, writable OSVERSIONINFOW whose size field is set, as required.
    let status = unsafe { RtlGetVersion(&mut info) };
    let version = if status.is_ok() {
        format!(
            "{}.{}.{}",
            info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber
        )
    } else {
        format!("unknown (NTSTATUS {:#010x})", status.0)
    };
    section.entry(Status::Info, "windows", version);

    let (status, arch) = architecture();
    section.entry(status, "arch", arch);

    // SAFETY: the call takes no pointers; thread 0 means the calling thread.
    let layout = unsafe { GetKeyboardLayout(0) };
    section.entry(
        Status::Info,
        "keyboard layout",
        format!("{:#010x}", layout.0 as usize),
    );
}

/// This build's architecture, and whether Windows is emulating it.
fn architecture() -> (Status, String) {
    let built = std::env::consts::ARCH;
    let mut process = IMAGE_FILE_MACHINE::default();
    let mut native = IMAGE_FILE_MACHINE::default();
    // SAFETY: both pointers refer to live locals for the duration of the call, and the
    // pseudo-handle from GetCurrentProcess needs no closing.
    let result = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, Some(&mut native)) };
    if let Err(err) = result {
        return (
            Status::Info,
            format!("{built} (native machine unknown: {err})"),
        );
    }
    let native = match native {
        IMAGE_FILE_MACHINE_AMD64 => "x86_64",
        IMAGE_FILE_MACHINE_ARM64 => "aarch64",
        other => {
            return (
                Status::Info,
                format!("{built} on machine type {:#06x}", other.0),
            );
        }
    };
    if native == built {
        (Status::Info, built.to_owned())
    } else {
        (
            Status::Warn,
            format!("{built} build emulated on {native}: use the {native} build"),
        )
    }
}

fn session(section: &mut Section) {
    let mut id = 0;
    // SAFETY: id is a live local.
    match unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) } {
        Ok(()) if id == 0 => section.entry(
            Status::Warn,
            "session",
            "0, the services session, which has no interactive desktop",
        ),
        Ok(()) => section.entry(Status::Ok, "session", id.to_string()),
        Err(err) => section.entry(Status::Warn, "session", err.to_string()),
    };

    // SAFETY: the call takes no pointers.
    if unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0 {
        section.entry(
            Status::Warn,
            "remote session",
            "yes: raw input reports absolute positions here, so test capture on hardware",
        );
    }

    token(section);
    input_desktop(section);
}

fn token(section: &mut Section) {
    let mut token = HANDLE::default();
    // SAFETY: token is a live local, and the pseudo-handle from GetCurrentProcess needs no
    // closing.
    if let Err(err) = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } {
        section.entry(Status::Warn, "token", err.to_string());
        return;
    }
    let integrity = integrity_level(token);
    let elevated = query_u32(token, TokenElevation);
    let ui_access = query_u32(token, TokenUIAccess);
    // SAFETY: token was opened above and is closed exactly once.
    let _ = unsafe { CloseHandle(token) };

    match integrity {
        Ok(rid) => {
            let level = integrity_name(rid);
            let note = if rid < SECURITY_MANDATORY_HIGH_RID as u32 {
                ": elevated windows and UAC prompts ignore this process's input"
            } else {
                ""
            };
            section.entry(Status::Info, "integrity", format!("{level}{note}"));
        }
        Err(err) => {
            section.entry(Status::Warn, "integrity", err.to_string());
        }
    }
    match elevated {
        Ok(value) => section.entry(Status::Info, "elevated", yes_no(value)),
        Err(err) => section.entry(Status::Warn, "elevated", err.to_string()),
    };
    match ui_access {
        Ok(value) => section.entry(Status::Info, "UIAccess", yes_no(value)),
        Err(err) => section.entry(Status::Warn, "UIAccess", err.to_string()),
    };
}

fn yes_no(value: u32) -> &'static str {
    if value != 0 { "yes" } else { "no" }
}

/// Reads a token property that Windows returns as one DWORD, such as `TokenElevation` (whose
/// `TOKEN_ELEVATION` structure is a single DWORD) or `TokenUIAccess`.
fn query_u32(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> windows::core::Result<u32> {
    let mut value = 0u32;
    let mut written = 0u32;
    // SAFETY: value is a live u32 and its size is passed, which is all a DWORD-sized class needs.
    unsafe {
        GetTokenInformation(
            token,
            class,
            Some((&raw mut value).cast()),
            size_of::<u32>() as u32,
            &mut written,
        )
    }?;
    Ok(value)
}

/// The relative ID of the token's mandatory-integrity SID, such as 0x2000 for Medium.
fn integrity_level(token: HANDLE) -> windows::core::Result<u32> {
    let mut needed = 0u32;
    // SAFETY: a size query with no buffer; it fails with ERROR_INSUFFICIENT_BUFFER and sets needed.
    let _ = unsafe { GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed) };
    // u64 elements give the buffer the 8-byte alignment TOKEN_MANDATORY_LABEL needs.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
    // SAFETY: buffer is live, 8-byte aligned and at least `needed` bytes long.
    unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }?;
    // SAFETY: the call succeeded, so the buffer begins with a TOKEN_MANDATORY_LABEL whose SID
    // points into the same buffer, which outlives these reads.
    let rid = unsafe {
        let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        let sid = label.Label.Sid;
        match u32::from(*GetSidSubAuthorityCount(sid)).checked_sub(1) {
            Some(last) => *GetSidSubAuthority(sid, last),
            None => return Err(windows::core::Error::empty()),
        }
    };
    Ok(rid)
}

fn integrity_name(rid: u32) -> &'static str {
    let rid = rid as i32;
    if rid >= SECURITY_MANDATORY_SYSTEM_RID {
        "System"
    } else if rid >= SECURITY_MANDATORY_HIGH_RID {
        "High"
    } else if rid >= SECURITY_MANDATORY_MEDIUM_RID {
        "Medium"
    } else if rid >= SECURITY_MANDATORY_LOW_RID {
        "Low"
    } else {
        "Untrusted"
    }
}

fn input_desktop(section: &mut Section) {
    // SAFETY: the call takes no pointers; the handle is closed below.
    let desktop =
        match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
            Ok(desktop) => desktop,
            Err(err) => {
                section.entry(
                    Status::Warn,
                    "input desktop",
                    format!("cannot open ({err}); the secure desktop may be active"),
                );
                return;
            }
        };
    let mut name = [0u16; 256];
    // SAFETY: name is a live buffer whose size in bytes is passed.
    let result = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
    };
    // SAFETY: desktop came from OpenInputDesktop and is closed exactly once.
    let _ = unsafe { CloseDesktop(desktop) };
    match result {
        Ok(()) => {
            let name = utf16_until_nul(&name);
            let status = if name.eq_ignore_ascii_case("Default") {
                Status::Ok
            } else {
                Status::Warn
            };
            section.entry(status, "input desktop", name);
        }
        Err(err) => {
            section.entry(Status::Warn, "input desktop", err.to_string());
        }
    }
}

fn displays(section: &mut Section) {
    let mut monitors: Vec<HMONITOR> = Vec::new();
    // SAFETY: collect_monitor runs synchronously inside EnumDisplayMonitors, while monitors is
    // alive and reachable only through the pointer passed as dwdata.
    let complete = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM(&raw mut monitors as isize),
        )
    };
    if monitors.is_empty() {
        section.entry(
            Status::Missing,
            "monitors",
            "none: this session has no interactive desktop",
        );
        return;
    }
    if !complete.as_bool() {
        section.entry(Status::Warn, "monitors", "enumeration stopped early");
    }
    for (index, &monitor) in monitors.iter().enumerate() {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: info is a live MONITORINFOEXW with cbSize set, which GetMonitorInfoW accepts
        // through a pointer to its leading MONITORINFO.
        if !unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) }.as_bool() {
            continue;
        }
        let (mut dpi_x, mut dpi_y) = (0, 0);
        // SAFETY: both pointers refer to live locals.
        let dpi = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
        let scale = match dpi {
            Ok(()) => format!("{dpi_x} DPI ({}%)", dpi_x * 100 / 96),
            Err(err) => format!("DPI unknown ({err})"),
        };
        let RECT {
            left,
            top,
            right,
            bottom,
        } = info.monitorInfo.rcMonitor;
        let primary = if info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0 {
            ", primary"
        } else {
            ""
        };
        section.entry(
            Status::Info,
            format!("monitor {}", index + 1),
            format!(
                "{}  {}x{} at ({left}, {top})  {scale}{primary}",
                utf16_until_nul(&info.szDevice),
                right - left,
                bottom - top,
            ),
        );
    }
}

unsafe extern "system" fn collect_monitor(
    monitor: HMONITOR,
    _dc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // SAFETY: data carries the pointer to the Vec<HMONITOR> that displays() handed to
    // EnumDisplayMonitors; it is alive and not otherwise accessed during the enumeration.
    let monitors = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
    monitors.push(monitor);
    true.into()
}

fn utf16_until_nul(buffer: &[u16]) -> String {
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

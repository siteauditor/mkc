//! The input desktop: the one that receives the keyboard and mouse. In a signed-in session it is
//! "Default". While the lock screen, the sign-in screen or an admin prompt shows, it is
//! "Winlogon", which only the system account may open. A thread hooks and injects input on its
//! own desktop, so mkc's input thread follows the input desktop when it may.

use std::ffi::c_void;

use anyhow::{Context, Result};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop,
    GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

/// Every right on a desktop: mkc creates windows, hooks and injects there.
const ALL_ACCESS: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x1000_0000);

/// An open handle to the desktop that received input when it was opened.
pub struct InputDesktop {
    handle: HDESK,
    name: String,
}

// SAFETY: a desktop handle is valid on any thread of the process that opened it.
unsafe impl Send for InputDesktop {}

impl InputDesktop {
    /// Opens the desktop that receives input now. Opening Winlogon takes the system account.
    pub fn open() -> Result<Self> {
        // SAFETY: the call takes no pointers; the handle is closed on drop.
        let handle = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, ALL_ACCESS) }
            .context("opening the input desktop")?;
        let name = object_name(handle).unwrap_or_default();
        Ok(Self { handle, name })
    }

    /// Its name, such as "Default" or "Winlogon".
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Makes it the calling thread's desktop. The thread must not own windows or hooks yet.
    pub fn attach(&self) -> Result<()> {
        // SAFETY: the handle is open while `self` lives.
        unsafe { SetThreadDesktop(self.handle) }
            .with_context(|| format!("moving a thread to the {} desktop", self.name))
    }

    /// The raw handle, for a thread that attaches to it while `self` lives.
    pub fn raw(&self) -> isize {
        self.handle.0 as isize
    }
}

impl Drop for InputDesktop {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenInputDesktop and is closed once. Closing it does not
        // detach threads already on it.
        let _ = unsafe { CloseDesktop(self.handle) };
    }
}

/// Attaches the calling thread to the desktop `raw`, as [`InputDesktop::raw`] gave it.
///
/// # Safety
///
/// `raw` must be the handle of an [`InputDesktop`] that outlives the thread's use of it.
pub unsafe fn attach_raw(raw: isize) -> Result<()> {
    // SAFETY: the caller keeps the desktop open.
    unsafe { SetThreadDesktop(HDESK(raw as *mut c_void)) }.context("moving a thread to a desktop")
}

/// The name of the calling thread's desktop.
pub fn thread_name() -> Option<String> {
    // SAFETY: the call takes no pointers; the handle it returns needs no closing.
    let handle = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    object_name(handle).ok()
}

/// The name of the desktop receiving input now, if this process may open it.
pub fn input_name() -> Option<String> {
    InputDesktop::open()
        .ok()
        .map(|desktop| desktop.name().to_owned())
}

fn object_name(handle: HDESK) -> Result<String> {
    let mut buffer = [0u16; 128];
    let mut needed = 0u32;
    // SAFETY: the buffer holds 256 bytes, as stated; Windows writes a NUL-terminated name.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(handle.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            u32::try_from(size_of_val(&buffer)).unwrap_or(0),
            Some(&raw mut needed),
        )
    }
    .context("reading the desktop's name")?;
    let len = buffer.iter().position(|&unit| unit == 0).unwrap_or(0);
    Ok(String::from_utf16_lossy(&buffer[..len]))
}

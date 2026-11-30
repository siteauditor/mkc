//! The console window. mkc is a console program, so that shells wait for its commands and show
//! their output. Its manifest asks Windows 11 24H2 and later not to give it a console when it is
//! started outside a terminal; on older Windows a background agent gives back the one it got.

use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};

/// Closes this process's console window if no other process shares it, which is the case when
/// Windows created it just for this process.
pub fn leave_own_console() {
    let mut processes = [0u32; 2];
    // SAFETY: the buffer is valid for the call.
    let sharing = unsafe { GetConsoleProcessList(&mut processes) };
    if sharing == 1 {
        // SAFETY: the call takes no pointers.
        let _ = unsafe { FreeConsole() };
    }
}

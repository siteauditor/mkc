//! Scheduling for input work.
//!
//! Windows 11 throttles background processes to save power ("efficiency mode"): their threads
//! run on efficiency cores at low clock speeds with coarse timers. mkc runs in the background
//! by design, and a throttled hook or injection thread adds lag to every event, so mkc opts out
//! and runs its input threads ahead of ordinary work.

use windows::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetCurrentThread,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
    ProcessPowerThrottling, SetPriorityClass, SetProcessInformation, SetThreadPriority,
    THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_TIME_CRITICAL,
};

/// Exempts this process from power throttling and raises it above ordinary apps.
pub fn prioritize_process() -> windows::core::Result<()> {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        // Zero for each controlled policy turns it off.
        StateMask: 0,
    };
    // SAFETY: `state` is a live PROCESS_POWER_THROTTLING_STATE, and its size is passed with it.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )?;
        SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS)
    }
}

/// What a thread does, which decides how urgently it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    /// Answers the low-level hooks. Windows holds all mouse and keyboard input until a hook
    /// returns, so this thread must never wait for a processor.
    Hooks,
    /// Injects input.
    Input,
}

/// Runs the calling thread at the priority `urgency` calls for.
pub fn prioritize_thread(urgency: Urgency) -> windows::core::Result<()> {
    let priority = match urgency {
        Urgency::Hooks => THREAD_PRIORITY_TIME_CRITICAL,
        Urgency::Input => THREAD_PRIORITY_HIGHEST,
    };
    // SAFETY: the calls take no pointers.
    unsafe { SetThreadPriority(GetCurrentThread(), priority) }
}

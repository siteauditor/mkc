//! `mkc spike`: hands-on experiments with this OS's input and clipboard interfaces, run on a real
//! desktop by a person who approves dialogs and watches the results.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{Spike, run};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Spike, run};

pub use crate::EdgeArg;

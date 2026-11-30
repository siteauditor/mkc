//! Linux backends: the XDG desktop portals (InputCapture, RemoteDesktop with libei, Clipboard),
//! the wlroots virtual-input and data-control protocols, X11, and the optional uinput system
//! mode.
//!
//! Phase 0 provides [`probe`], which reports what the running desktop offers. The backends
//! arrive in phase 1 (portals) and phase 4 (wlroots, X11 and system mode).

#![cfg(target_os = "linux")]

mod probe;

pub use probe::{probe, probe_async};

//! Linux backends: the XDG desktop portals (InputCapture, RemoteDesktop with libei, Clipboard),
//! the wlroots virtual-input and data-control protocols, X11, and the optional uinput system
//! mode.
//!
//! Phase 1 provides the portal path GNOME and KDE need: [`portal`] negotiates the sessions and
//! [`ei`] carries the input over libei. The wlroots, X11 and uinput backends arrive in phase 4.

#![cfg(target_os = "linux")]

pub mod desktop_entry;
pub mod ei;
pub mod idle;
pub mod portal;
mod probe;
mod token;
pub mod tray;

pub use probe::{probe, probe_async};
pub use token::TokenStore;

//! Linux backends: the XDG desktop portals (InputCapture, RemoteDesktop with libei, Clipboard),
//! the wlroots virtual-input and data-control protocols, X11, and the optional uinput system
//! mode.
//!
//! [`portal`] negotiates the sessions GNOME and KDE need, and [`ei`] carries their input over
//! libei. [`x11`] serves X11 sessions, and [`wlr`] the wlroots compositors, which offer no input
//! portals.

#![cfg(target_os = "linux")]

pub mod desktop_entry;
pub mod ei;
pub mod idle;
pub mod idle_watch;
pub mod portal;
mod probe;
pub mod seat;
mod token;
pub mod tray;
pub mod wlr;
pub mod x11;

pub use probe::{probe, probe_async};
pub use token::TokenStore;

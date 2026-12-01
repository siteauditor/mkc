//! Platform-neutral engine pieces shared by the agent and the CLI.
//!
//! The [`input`] event model that capture and injection backends exchange, the desktop geometry
//! in [`layout`] that decides where crossings land, and the [`probe`] report.

pub mod clipboard;
pub mod desktop;
pub mod files;
pub mod input;
pub mod layout;
pub mod probe;
pub mod tray;

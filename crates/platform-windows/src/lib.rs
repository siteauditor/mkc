//! Windows backends: low-level hooks capture input, `SendInput` injects it, and a clipboard
//! listener reports changes without echoing mkc's own writes.
//!
//! [`hook::Hooks`] runs the hooks on their own thread with a watchdog. [`inject::Injector`] marks
//! everything it sends, so the hooks let mkc's own input through. With `mkc install --system`,
//! the [`service`] runs mkc as the system account in the signed-in session, which follows the
//! input [`desktop`] to the lock screen and admin prompts.

#![cfg(windows)]

pub mod autostart;
pub mod clipboard;
pub mod clipboard_helper;
pub mod console;
pub mod desktop;
pub mod display;
pub mod dpapi;
pub mod folders;
pub mod hook;
pub mod inject;
pub mod keys;
pub mod network;
pub mod priority;
mod probe;
pub mod security;
pub mod service;
pub mod shortcut;
pub mod state;
pub mod tray;

pub use probe::probe;

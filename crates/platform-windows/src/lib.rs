//! Windows backends: low-level hooks and Raw Input for capture, scan-code `SendInput` for
//! injection, the clipboard listener, and later the opt-in launcher service.
//!
//! Phase 0 provides [`probe`], which reports what this session can reach. The backends arrive in
//! phase 2.

#![cfg(windows)]

mod probe;

pub use probe::probe;

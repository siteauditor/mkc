//! Wire types for the mkc protocol.
//!
//! Keys travel by physical position, identified by their USB HID usage ([`HidUsage`]): the one
//! identity that maps one-to-one onto Windows scan codes, Linux evdev codes, XKB keycodes and
//! W3C `code` names. Messages, capabilities and framing arrive with protocol v0 in phase 3.

pub mod keys;

pub use keys::HidUsage;

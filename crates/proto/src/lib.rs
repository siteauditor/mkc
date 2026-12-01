//! Wire types for the mkc protocol.
//!
//! Keys travel by physical position, identified by their USB HID usage ([`HidUsage`]): the one
//! identity that maps one-to-one onto Windows scan codes, Linux evdev codes, XKB keycodes and
//! W3C `code` names. [`message`] defines protocol v0's messages and [`frame`] how they travel.

pub mod bundle;
pub mod frame;
pub mod keys;
pub mod message;
pub mod pairing;

pub use keys::HidUsage;
pub use message::{Edge, Message, PointerButton, Transfer};

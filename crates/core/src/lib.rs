//! Platform-neutral engine pieces shared by the agent and the CLI.
//!
//! So far: the [`input`] event model that capture and injection backends exchange, and the
//! [`probe`] report. The backend traits, the edge layout and key-state tracking follow once the
//! Windows backend exists alongside the Linux one.

pub mod input;
pub mod layout;
pub mod probe;

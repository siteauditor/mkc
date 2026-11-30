//! Platform-neutral engine pieces shared by the agent and the CLI.
//!
//! Phase 0 holds only the [`probe`] report. The backend traits for capture, injection and the
//! clipboard, the edge layout and key-state tracking arrive in phases 1 to 3.

pub mod probe;

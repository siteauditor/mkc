//! The per-session agent: the only always-on mkc process. It runs as the signed-in user and owns
//! capture, injection, networking, the clipboard and the tray, and it serves the CLI and the
//! settings window over authenticated local IPC.
//!
//! Empty until phase 3 wires the platform backends to the transport.

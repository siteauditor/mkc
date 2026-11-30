//! Transport for mkc: QUIC through quinn, with mutual TLS pinned on each device key's SHA-256.
//!
//! [`Identity`] is this device's key and [`Trust`] the peers it accepts. [`Network`] runs the
//! QUIC endpoint: it dials the peers it has addresses for, accepts the others, and reports each
//! authenticated [`Link`] with its peer's `Hello`. A device that is not trusted fails the TLS
//! handshake, so mkc never reads a byte it sends.
//!
//! Each link carries a high-priority control stream for crossings and input, and a stream per
//! clipboard transfer, so a large clipboard never delays a keystroke. Motion datagrams, the TCP
//! fallback, PAKE pairing and discovery arrive in phase 4.

mod identity;
mod network;
mod tls;

pub use identity::{Fingerprint, Identity};
pub use network::{Link, NetEvent, Network};
pub use tls::Trust;

//! Transport for mkc: QUIC through quinn, with mutual TLS pinned on each device key's SHA-256.
//!
//! [`Identity`] is this device's key and [`Trust`] the peers it accepts. [`Network`] runs the
//! QUIC endpoint: it dials the peers it has addresses for, accepts the others, and reports each
//! authenticated [`Link`] with its peer's `Hello`. A device that is not trusted fails the TLS
//! handshake, so mkc never reads a byte it sends.
//!
//! Each link carries a high-priority control stream for crossings and input, and a stream per
//! clipboard transfer, so a large clipboard never delays a keystroke.
//!
//! Two devices that do not trust each other yet pair with a six-digit code ([`pairing`]), and
//! [`Discovery`] finds mkc on the local network, so paired devices reach each other wherever the
//! network puts them.

mod discovery;
mod identity;
mod network;
pub mod pairing;
mod tls;

pub use discovery::{Advert, Discovery, Nearby, SERVICE, Sighting};
pub use identity::{Fingerprint, Identity};
pub use network::{Link, NetEvent, Network, SESSION_PREFIX, UNREACHABLE};
pub use pairing::{Check, Paired, PairingCode};
pub use tls::Trust;

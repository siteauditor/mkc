//! Pairing messages: what two devices that do not trust each other yet exchange to change that,
//! on a QUIC connection of its own (ALPN [`ALPN_PAIR`]), in frames like every other message.
//!
//! The device that dials is the initiator; the device showing the code is the responder.
//!
//! 1. initiator → responder: [`PairMessage::Spake`]
//! 2. responder → initiator: [`PairMessage::Spake`]
//! 3. initiator → responder: [`PairMessage::Confirm`]
//! 4. responder → initiator: [`PairMessage::Confirm`], then [`PairMessage::About`]
//! 5. initiator → responder: [`PairMessage::About`], with the edge the responder should use
//! 6. responder → initiator: [`PairMessage::Accepted`] or [`PairMessage::Refused`]

use serde::{Deserialize, Serialize};

use crate::message::{Edge, Invalid, limits};

/// The ALPN of a pairing connection.
pub const ALPN_PAIR: &[u8] = b"mkc-pair/0";

/// The largest pairing frame's payload.
pub const MAX_PAIRING: usize = 1024;

/// The length of a SPAKE2 message on the Ed25519 group: a side byte and a point.
pub const SPAKE_BYTES: usize = 33;

/// The length of a confirmation: an HMAC-SHA256.
pub const CONFIRM_BYTES: usize = 32;

/// The longest OS name in [`About`].
pub const OS_BYTES: usize = 32;

/// The longest reason in [`PairMessage::Refused`].
pub const REASON_BYTES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairMessage {
    /// A SPAKE2 message.
    Spake(Vec<u8>),
    /// Proof that the sender holds the key SPAKE2 agreed on, bound to this connection.
    Confirm(Vec<u8>),
    /// Who the sender is, sent only once both proofs check out.
    About(About),
    /// The responder keeps the pairing.
    Accepted,
    /// The responder cannot keep the pairing, and why.
    Refused(String),
}

/// A device describing itself to the device it pairs with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct About {
    /// The sender's machine name.
    pub name: String,
    /// The sender's OS, as Rust's `std::env::consts::OS` names it.
    pub os: String,
    /// The edge of the receiver's desktop that leads to the sender. Only the initiator sends
    /// one: its user said where the responder is, and this is the opposite edge.
    pub edge: Option<Edge>,
}

impl PairMessage {
    /// Checks the lengths a peer could get wrong on purpose.
    pub fn validate(&self) -> Result<(), Invalid> {
        match self {
            Self::Spake(message) if message.len() != SPAKE_BYTES => {
                Err(Invalid("a SPAKE2 message of the wrong length"))
            }
            Self::Confirm(mac) if mac.len() != CONFIRM_BYTES => {
                Err(Invalid("a confirmation of the wrong length"))
            }
            Self::About(about) if about.name.trim().is_empty() => Err(Invalid("an empty name")),
            Self::About(about) if about.name.len() > limits::NAME_BYTES => {
                Err(Invalid("a name that is too long"))
            }
            Self::About(about) if about.os.len() > OS_BYTES => {
                Err(Invalid("an OS name that is too long"))
            }
            Self::Refused(reason) if reason.len() > REASON_BYTES => {
                Err(Invalid("a reason that is too long"))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{About, MAX_PAIRING, PairMessage, SPAKE_BYTES};
    use crate::frame;
    use crate::message::Edge;

    #[test]
    fn pairing_messages_round_trip_and_are_checked() {
        let about = PairMessage::About(About {
            name: "desk".into(),
            os: "linux".into(),
            edge: Some(Edge::Left),
        });
        let bytes = frame::encode(&about, MAX_PAIRING).unwrap();
        let back: PairMessage = frame::decode(&bytes[frame::HEADER..]).unwrap();
        assert_eq!(back, about);
        assert!(about.validate().is_ok());

        assert!(PairMessage::Spake(vec![0; SPAKE_BYTES]).validate().is_ok());
        assert!(PairMessage::Spake(vec![0; 32]).validate().is_err());
        assert!(PairMessage::Confirm(vec![0; 31]).validate().is_err());
        let long = PairMessage::About(About {
            name: "x".repeat(65),
            os: "linux".into(),
            edge: None,
        });
        assert!(long.validate().is_err());
    }
}

//! Framing: each message travels as a 4-byte little-endian payload length followed by its
//! postcard encoding. A reader checks the length against the stream's limit before reading or
//! allocating anything, and a frame must decode exactly, with no bytes left over.

use std::fmt;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::message::{Invalid, Message, Transfer, limits};

/// The length prefix's size.
pub const HEADER: usize = 4;
/// The largest control-stream payload.
pub const MAX_CONTROL: usize = 16 * 1024;
/// The largest datagram payload: motion and scrolling are a few bytes, far below what QUIC
/// carries in one packet.
pub const MAX_DATAGRAM: usize = 64;
/// The largest bulk-stream payload: clipboard data at its limit, plus the encoding's overhead.
pub const MAX_TRANSFER: usize = limits::CLIPBOARD_BYTES + 32;

/// A frame that could not be encoded or decoded.
#[derive(Debug)]
pub enum FrameError {
    /// The payload exceeds the stream's limit.
    TooLong {
        len: usize,
        max: usize,
    },
    Encode(postcard::Error),
    Decode(postcard::Error),
    /// The payload held more than one value.
    Trailing(usize),
    /// The value decoded but breaks a protocol rule.
    Invalid(Invalid),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::TooLong { len, max } => {
                write!(f, "a {len}-byte frame exceeds the {max}-byte limit")
            }
            FrameError::Encode(err) => write!(f, "encoding a frame: {err}"),
            FrameError::Decode(err) => write!(f, "decoding a frame: {err}"),
            FrameError::Trailing(len) => write!(f, "{len} stray bytes after a frame's value"),
            FrameError::Invalid(err) => write!(f, "invalid message: {err}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Encodes `value` as a frame: its length, then its postcard bytes.
pub fn encode<T: Serialize>(value: &T, max: usize) -> Result<Vec<u8>, FrameError> {
    let mut bytes = postcard::to_extend(value, vec![0; HEADER]).map_err(FrameError::Encode)?;
    let len = bytes.len() - HEADER;
    if len > max {
        return Err(FrameError::TooLong { len, max });
    }
    let prefix = u32::try_from(len).map_err(|_| FrameError::TooLong { len, max })?;
    bytes[..HEADER].copy_from_slice(&prefix.to_le_bytes());
    Ok(bytes)
}

/// The payload length a frame header announces, if within `max`.
pub fn payload_len(header: [u8; HEADER], max: usize) -> Result<usize, FrameError> {
    let len = u32::from_le_bytes(header) as usize;
    if len > max {
        return Err(FrameError::TooLong { len, max });
    }
    Ok(len)
}

/// Decodes a payload that must hold exactly one value.
pub fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T, FrameError> {
    let (value, rest) = postcard::take_from_bytes(payload).map_err(FrameError::Decode)?;
    if !rest.is_empty() {
        return Err(FrameError::Trailing(rest.len()));
    }
    Ok(value)
}

/// Encodes a control-stream message.
pub fn encode_message(message: &Message) -> Result<Vec<u8>, FrameError> {
    encode(message, MAX_CONTROL)
}

/// Decodes and checks a control-stream payload.
pub fn decode_message(payload: &[u8]) -> Result<Message, FrameError> {
    let message: Message = decode(payload)?;
    message.check().map_err(FrameError::Invalid)?;
    Ok(message)
}

/// Encodes a message to send as a datagram, which carries its own length: no header.
pub fn encode_datagram(message: &Message) -> Result<Vec<u8>, FrameError> {
    let bytes = encode(message, MAX_DATAGRAM)?;
    Ok(bytes[HEADER..].to_vec())
}

/// Decodes and checks a datagram, which may carry only what may travel as one.
pub fn decode_datagram(payload: &[u8]) -> Result<Message, FrameError> {
    if payload.len() > MAX_DATAGRAM {
        return Err(FrameError::TooLong {
            len: payload.len(),
            max: MAX_DATAGRAM,
        });
    }
    let message = decode_message(payload)?;
    if !message.may_travel_as_datagram() {
        return Err(FrameError::Invalid(Invalid(
            "only motion and scrolling travel as datagrams",
        )));
    }
    Ok(message)
}

/// Encodes a bulk-stream transfer.
pub fn encode_transfer(transfer: &Transfer) -> Result<Vec<u8>, FrameError> {
    encode(transfer, MAX_TRANSFER)
}

/// Decodes and checks a bulk-stream payload.
pub fn decode_transfer(payload: &[u8]) -> Result<Transfer, FrameError> {
    let transfer: Transfer = decode(payload)?;
    transfer.check().map_err(FrameError::Invalid)?;
    Ok(transfer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HidUsage;
    use crate::message::{Capability, Edge, Enter, Hello, Locks, Monitor, PointerButton, Scroll};

    fn payload(message: &Message) -> Vec<u8> {
        encode_message(message).unwrap()[HEADER..].to_vec()
    }

    fn hello() -> Hello {
        Hello {
            protocol: 0,
            name: "desk".into(),
            os: "linux".into(),
            version: "0.1.0".into(),
            capabilities: vec![Capability::new("input", 0)],
            monitors: vec![Monitor {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
            }],
        }
    }

    #[test]
    fn every_message_round_trips() {
        let messages = [
            Message::Hello(hello()),
            Message::Enter(Enter {
                epoch: 7,
                edge: Edge::Left,
                fraction: 0.25,
                keys: vec![HidUsage::SHIFT_LEFT],
                buttons: vec![PointerButton::Other(9)],
                locks: Some(Locks {
                    caps: true,
                    num: false,
                    scroll: false,
                }),
            }),
            Message::Leave { epoch: 7 },
            Message::Return {
                epoch: 7,
                fraction: 1.0,
            },
            Message::Heartbeat { epoch: 7 },
            Message::Key {
                epoch: 7,
                key: HidUsage::KEY_A,
                pressed: true,
            },
            Message::Button {
                epoch: 7,
                button: PointerButton::Back,
                pressed: false,
            },
            Message::Motion {
                epoch: 7,
                dx: -1.5,
                dy: 0.25,
            },
            Message::Scroll {
                epoch: 7,
                scroll: Scroll::Discrete {
                    x120: 0,
                    y120: -120,
                },
            },
            Message::Scroll {
                epoch: 7,
                scroll: Scroll::Smooth { dx: 0.5, dy: 3.0 },
            },
            Message::Scroll {
                epoch: 7,
                scroll: Scroll::Stop { x: false, y: true },
            },
            Message::ClipboardOffer {
                serial: 3,
                formats: vec!["text/plain;charset=utf-8".into(), "image/png".into()],
            },
            Message::ClipboardFetch {
                request: 1,
                serial: 3,
                format: "image/png".into(),
                max: 32 << 20,
            },
            Message::ClipboardRefused {
                request: 1,
                reason: "the clipboard changed".into(),
            },
            Message::Monitors {
                monitors: vec![Monitor {
                    x: -1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: 1.25,
                }],
            },
            Message::Placement {
                edge: Edge::Left,
                since: 1_764_576_000,
            },
            Message::ClipboardOfferAged {
                serial: 4,
                formats: vec!["text/html".into()],
                age_ms: 90_000,
            },
            Message::ScreenLocked,
        ];
        for message in messages {
            let frame = encode_message(&message).unwrap();
            let len = payload_len(frame[..HEADER].try_into().unwrap(), MAX_CONTROL).unwrap();
            assert_eq!(len, frame.len() - HEADER);
            assert_eq!(decode_message(&frame[HEADER..]).unwrap(), message);
        }
    }

    #[test]
    fn the_wire_encoding_is_stable() {
        // Variant indices and varints: reordering an enum breaks these, and every older peer.
        assert_eq!(payload(&Message::Leave { epoch: 1 }), [2, 1]);
        assert_eq!(payload(&Message::Heartbeat { epoch: 300 }), [4, 0xAC, 0x02]);
        // New messages go at the end: older peers decode everything before them unchanged.
        assert_eq!(
            payload(&Message::Placement {
                edge: Edge::Top,
                since: 5
            }),
            [13, 2, 5]
        );
        assert_eq!(
            payload(&Message::Key {
                epoch: 1,
                key: HidUsage::KEY_A,
                pressed: true
            }),
            [5, 1, 0x84, 0x80, 0x1C, 1]
        );
        assert_eq!(
            payload(&Message::Button {
                epoch: 2,
                button: PointerButton::Right,
                pressed: false
            }),
            [6, 2, 1, 0]
        );
        let frame = encode_transfer(&Transfer::ClipboardText { text: "hi".into() }).unwrap();
        assert_eq!(frame, [4, 0, 0, 0, 0, 2, b'h', b'i']);
        // Clipboard data travels as its raw bytes behind a length.
        let frame = encode_transfer(&Transfer::ClipboardData {
            request: 5,
            data: vec![0xAB, 0xCD],
        })
        .unwrap();
        assert_eq!(frame, [5, 0, 0, 0, 1, 5, 2, 0xAB, 0xCD]);
        assert_eq!(
            decode_transfer(&frame[HEADER..]).unwrap(),
            Transfer::ClipboardData {
                request: 5,
                data: vec![0xAB, 0xCD]
            }
        );
        assert_eq!(
            payload(&Message::ClipboardOffer {
                serial: 1,
                formats: vec!["a".into()]
            }),
            [9, 1, 1, 1, b'a']
        );
    }

    #[test]
    fn oversized_frames_are_refused_before_reading() {
        let header = (MAX_CONTROL as u32 + 1).to_le_bytes();
        assert!(matches!(
            payload_len(header, MAX_CONTROL),
            Err(FrameError::TooLong { .. })
        ));
        let long = Message::Hello(Hello {
            name: "x".repeat(MAX_CONTROL),
            ..hello()
        });
        assert!(matches!(
            encode_message(&long),
            Err(FrameError::TooLong { .. })
        ));
    }

    #[test]
    fn malformed_payloads_fail_cleanly() {
        for payload in [&[][..], &[99], &[0xFF; 8], &[5, 1, 0x84]] {
            assert!(decode_message(payload).is_err(), "{payload:?}");
        }
        // One message followed by stray bytes is not a frame.
        assert!(matches!(
            decode_message(&[2, 1, 0]),
            Err(FrameError::Trailing(1))
        ));
    }

    #[test]
    fn decoded_messages_are_checked() {
        let invalid = [
            Message::Motion {
                epoch: 1,
                dx: f32::NAN,
                dy: 0.0,
            },
            Message::Return {
                epoch: 1,
                fraction: 1.5,
            },
            Message::Hello(Hello {
                name: "n".repeat(65),
                ..hello()
            }),
            Message::Enter(Enter {
                epoch: 1,
                edge: Edge::Top,
                fraction: 0.5,
                keys: vec![HidUsage::KEY_A; 33],
                buttons: Vec::new(),
                locks: None,
            }),
            Message::ClipboardOffer {
                serial: 1,
                formats: vec!["text/html".into(); 9],
            },
            Message::ClipboardFetch {
                request: 1,
                serial: 1,
                format: "x".repeat(65),
                max: 1,
            },
            Message::ClipboardRefused {
                request: 1,
                reason: "r".repeat(257),
            },
            Message::Monitors {
                monitors: vec![
                    Monitor {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                        scale: 1.0,
                    };
                    17
                ],
            },
            Message::ClipboardOfferAged {
                serial: 1,
                formats: vec!["text/html".into(); 9],
                age_ms: 0,
            },
        ];
        for message in invalid {
            let frame = encode_message(&message).unwrap();
            assert!(
                matches!(
                    decode_message(&frame[HEADER..]),
                    Err(FrameError::Invalid(_))
                ),
                "{message:?}"
            );
        }
    }

    #[test]
    fn only_motion_and_smooth_scrolling_travel_as_datagrams() {
        let motion = Message::Motion {
            epoch: 4,
            dx: 1.5,
            dy: -3.0,
        };
        let datagram = encode_datagram(&motion).unwrap();
        assert_eq!(decode_datagram(&datagram).unwrap(), motion);
        let smooth = Message::Scroll {
            epoch: 4,
            scroll: Scroll::Smooth { dx: 0.0, dy: 2.0 },
        };
        assert!(smooth.may_travel_as_datagram());
        for reliable in [
            Message::Key {
                epoch: 4,
                key: HidUsage::KEY_A,
                pressed: true,
            },
            Message::Scroll {
                epoch: 4,
                scroll: Scroll::Discrete { x120: 0, y120: 120 },
            },
            Message::Leave { epoch: 4 },
        ] {
            assert!(!reliable.may_travel_as_datagram());
            let payload = encode_datagram(&reliable).unwrap();
            assert!(matches!(
                decode_datagram(&payload),
                Err(FrameError::Invalid(_))
            ));
        }
        assert!(matches!(
            decode_datagram(&[0; MAX_DATAGRAM + 1]),
            Err(FrameError::TooLong { .. })
        ));
    }

    #[test]
    fn hello_reports_capabilities_by_version() {
        let hello = hello();
        assert!(hello.supports("input", 0));
        assert!(!hello.supports("input", 1));
        assert!(!hello.supports("clipboard-text", 0));
    }
}

//! Protocol v0: the messages two mkc agents exchange.
//!
//! A connection carries one control stream each way for [`Message`]s: the handshake, crossings
//! and input. Each clipboard transfer travels as a [`Transfer`] on a stream of its own, so a large
//! clipboard never delays a keystroke. Peers announce what they support as [`Capability`]s, each
//! with its own version, rather than relying on one global version number.
//!
//! postcard encodes an enum variant by its index, so variants keep their order forever: new ones
//! go at the end, behind a capability that tells the sender the receiver understands them.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::HidUsage;

/// The protocol generation. Peers must speak the same one; features within it are negotiated as
/// capabilities.
pub const PROTOCOL: u16 = 0;

/// QUIC's application protocol name for protocol v0: the handshake fails for any other.
pub const ALPN: &[u8] = b"mkc/0";

/// The capability to receive input crossings: `Enter` through `Scroll`.
pub const CAP_INPUT: &str = "input";
/// The capability to receive clipboard text as [`Transfer::ClipboardText`]. mkc no longer
/// announces it: [`CAP_CLIPBOARD`] took its place.
pub const CAP_CLIPBOARD_TEXT: &str = "clipboard-text";
/// The capability to receive pointer motion and smooth scrolling as QUIC datagrams: a lost one
/// is skipped rather than resent, so it holds nothing back. See
/// [`Message::may_travel_as_datagram`].
pub const CAP_DATAGRAMS: &str = "datagrams";
/// The capability to share the clipboard by offer and fetch: [`Message::ClipboardOffer`],
/// [`Message::ClipboardFetch`], [`Message::ClipboardRefused`] and [`Transfer::ClipboardData`].
/// Version 1 adds [`Message::ClipboardOfferAged`], which says how old a copy is.
pub const CAP_CLIPBOARD: &str = "clipboard";
/// The capability to receive [`Message::Monitors`] and [`Message::Placement`]: a peer's monitors
/// as they change, and where its user put the machines.
pub const CAP_LAYOUT: &str = "layout";
/// The capability to receive [`Message::ScreenLocked`].
pub const CAP_LOCK: &str = "lock";

/// The clipboard formats on the wire, as MIME types. A peer ignores formats it does not know, so
/// new ones need no new capability.
pub mod format {
    /// Text, in UTF-8.
    pub const TEXT: &str = "text/plain;charset=utf-8";
    /// Rich text, as HTML in UTF-8: a document or a fragment.
    pub const HTML: &str = "text/html";
    /// An image, as a PNG file.
    pub const PNG: &str = "image/png";
}

/// Hard limits on what a peer may send, checked after decoding.
pub mod limits {
    /// A machine's name, in bytes of UTF-8.
    pub const NAME_BYTES: usize = 64;
    /// Capabilities in a `Hello`.
    pub const CAPABILITIES: usize = 32;
    /// A capability's name, in bytes.
    pub const CAPABILITY_NAME_BYTES: usize = 32;
    /// Monitors in a `Hello`.
    pub const MONITORS: usize = 16;
    /// Keys an `Enter` may report as held.
    pub const HELD_KEYS: usize = 32;
    /// Buttons an `Enter` may report as held.
    pub const HELD_BUTTONS: usize = 8;
    /// Clipboard text, in bytes of UTF-8.
    pub const CLIPBOARD_TEXT_BYTES: usize = 16 << 20;
    /// Formats in a clipboard offer.
    pub const CLIPBOARD_FORMATS: usize = 8;
    /// A clipboard format's name, in bytes.
    pub const FORMAT_NAME_BYTES: usize = 64;
    /// One clipboard format's data.
    pub const CLIPBOARD_BYTES: usize = 64 << 20;
    /// The reason in a refusal, in bytes of UTF-8.
    pub const REASON_BYTES: usize = 256;
}

/// A desktop edge, where the pointer leaves for another machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    /// Every edge, in wire order.
    pub const ALL: [Edge; 4] = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];

    /// The edge where the pointer arrives on the neighbouring machine.
    pub fn opposite(self) -> Self {
        match self {
            Edge::Left => Edge::Right,
            Edge::Right => Edge::Left,
            Edge::Top => Edge::Bottom,
            Edge::Bottom => Edge::Top,
        }
    }
}

/// A pointer button, named by role rather than by any one OS's numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    /// The thumb button that navigates back (X1 on Windows).
    Back,
    /// The thumb button that navigates forward (X2 on Windows).
    Forward,
    /// A further button, by its HID Button-page number, from 6 upward.
    Other(u16),
}

/// A feature a peer supports, at its own version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    pub name: String,
    pub version: u16,
}

impl Capability {
    pub fn new(name: &str, version: u16) -> Self {
        Self {
            name: name.to_owned(),
            version,
        }
    }
}

/// A monitor in its machine's desktop coordinates: physical pixels on Windows, logical pixels on
/// Linux, with `scale` relating the two.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

/// The first message each way on the control stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    /// [`PROTOCOL`].
    pub protocol: u16,
    /// The machine's name, as its user set it.
    pub name: String,
    /// `windows` or `linux`.
    pub os: String,
    /// The mkc build, such as `0.1.0`.
    pub version: String,
    pub capabilities: Vec<Capability>,
    pub monitors: Vec<Monitor>,
}

impl Hello {
    /// Whether the peer supports `name` at `version` or later.
    pub fn supports(&self, name: &str, version: u16) -> bool {
        self.capabilities
            .iter()
            .any(|capability| capability.name == name && capability.version >= version)
    }
}

/// The states of the lock keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Locks {
    pub caps: bool,
    pub num: bool,
    pub scroll: bool,
}

/// The pointer crossed onto the receiving machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Enter {
    /// Numbers this crossing. Every input message carries it, so input from an earlier crossing
    /// is dropped.
    pub epoch: u32,
    /// The receiver's edge the pointer comes in through.
    pub edge: Edge,
    /// Where along that edge: 0 at its top or left end, 1 at the other.
    pub fraction: f32,
    /// Keys held on the sending machine that the receiver should press.
    pub keys: Vec<HidUsage>,
    /// Buttons held on the sending machine that the receiver should press.
    pub buttons: Vec<PointerButton>,
    /// The sender's lock keys, for the receiver to match, when the sender knows them.
    pub locks: Option<Locks>,
}

/// Scrolling, in the units of `mkc_core::input`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Scroll {
    /// 120ths of a wheel detent; positive `y` scrolls down and positive `x` right.
    Discrete { x120: i32, y120: i32 },
    /// Smooth scrolling in logical pixels.
    Smooth { dx: f32, dy: f32 },
    /// Smooth scrolling stopped on the flagged axes.
    Stop { x: bool, y: bool },
}

/// A control-stream message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Message {
    /// The handshake, sent first each way.
    Hello(Hello),
    /// The sender's pointer crossed onto the receiver.
    Enter(Enter),
    /// The crossing `epoch` is over: the receiver releases everything it holds for it.
    Leave {
        epoch: u32,
    },
    /// From the receiver: its pointer pushed back across the edge it came in through, at
    /// `fraction` along it, and the sender should take the pointer back.
    Return {
        epoch: u32,
        fraction: f32,
    },
    /// Sent both ways while a crossing is active, so each side notices the other's silence.
    Heartbeat {
        epoch: u32,
    },
    Key {
        epoch: u32,
        key: HidUsage,
        pressed: bool,
    },
    Button {
        epoch: u32,
        button: PointerButton,
        pressed: bool,
    },
    /// Relative pointer motion in the sender's logical pixels.
    Motion {
        epoch: u32,
        dx: f32,
        dy: f32,
    },
    Scroll {
        epoch: u32,
        scroll: Scroll,
    },
    /// The sender's clipboard changed, and it can provide these [`format`]s. `serial` numbers the
    /// change: a fetch names it, so whatever was copied after it is never sent in its place.
    ClipboardOffer {
        serial: u32,
        formats: Vec<String>,
    },
    /// Asks for offer `serial` in `format`, if it takes at most `max` bytes. The answer, a
    /// [`Transfer::ClipboardData`] or a [`Message::ClipboardRefused`], carries `request`.
    ClipboardFetch {
        request: u32,
        serial: u32,
        format: String,
        max: u64,
    },
    /// Fetch `request` cannot be served, and why, for the log.
    ClipboardRefused {
        request: u32,
        reason: String,
    },
    /// The sender's monitors changed, as when one is plugged in: they are now these. Sent to
    /// peers with [`CAP_LAYOUT`].
    Monitors {
        monitors: Vec<Monitor>,
    },
    /// The receiver sits beyond the sender's `edge`, as the sender's user placed it at `since`,
    /// in seconds since the Unix epoch. The newer placement of the two machines wins, so moving
    /// a machine on one of them moves this one on the other. Sent to peers with [`CAP_LAYOUT`].
    Placement {
        edge: Edge,
        since: u64,
    },
    /// As [`Message::ClipboardOffer`], for a copy made `age_ms` milliseconds ago, so that two
    /// machines that both copied while apart keep the newer copy. Sent to peers with
    /// [`CAP_CLIPBOARD`] version 1.
    ClipboardOfferAged {
        serial: u32,
        formats: Vec<String>,
        age_ms: u64,
    },
    /// The sender's user locked its screen: a receiver whose user wants it locks its own too.
    /// Sent to peers with [`CAP_LOCK`].
    ScreenLocked,
}

/// What a bulk stream carries: one transfer per stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Transfer {
    /// The sender's clipboard now holds this text. Sent to peers with [`CAP_CLIPBOARD_TEXT`].
    ClipboardText { text: String },
    /// The answer to fetch `request`: the offer in the format asked for.
    ClipboardData {
        request: u32,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
}

/// A decoded message that breaks a protocol rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invalid(pub &'static str);

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Invalid {}

fn ensure(condition: bool, rule: &'static str) -> Result<(), Invalid> {
    if condition {
        Ok(())
    } else {
        Err(Invalid(rule))
    }
}

fn fraction_ok(fraction: f32) -> bool {
    (0.0..=1.0).contains(&fraction)
}

fn format_ok(format: &str) -> bool {
    format.len() <= limits::FORMAT_NAME_BYTES
}

impl Message {
    /// Checks the rules postcard's types cannot express: lengths, counts and float ranges.
    pub fn check(&self) -> Result<(), Invalid> {
        match self {
            Message::Hello(hello) => {
                ensure(
                    hello.name.len() <= limits::NAME_BYTES,
                    "the machine name is too long",
                )?;
                ensure(
                    hello.os.len() <= limits::NAME_BYTES,
                    "the OS name is too long",
                )?;
                ensure(
                    hello.version.len() <= limits::NAME_BYTES,
                    "the version is too long",
                )?;
                ensure(
                    hello.capabilities.len() <= limits::CAPABILITIES,
                    "too many capabilities",
                )?;
                ensure(
                    hello
                        .capabilities
                        .iter()
                        .all(|capability| capability.name.len() <= limits::CAPABILITY_NAME_BYTES),
                    "a capability name is too long",
                )?;
                ensure(
                    hello.monitors.len() <= limits::MONITORS,
                    "too many monitors",
                )?;
                ensure(
                    hello
                        .monitors
                        .iter()
                        .all(|monitor| monitor.scale.is_finite() && monitor.scale > 0.0),
                    "a monitor scale is not a positive number",
                )
            }
            Message::Enter(enter) => {
                ensure(
                    fraction_ok(enter.fraction),
                    "the entry point is off the edge",
                )?;
                ensure(enter.keys.len() <= limits::HELD_KEYS, "too many held keys")?;
                ensure(
                    enter.buttons.len() <= limits::HELD_BUTTONS,
                    "too many held buttons",
                )
            }
            Message::Return { fraction, .. } => {
                ensure(fraction_ok(*fraction), "the return point is off the edge")
            }
            Message::Motion { dx, dy, .. } => {
                ensure(dx.is_finite() && dy.is_finite(), "motion is not finite")
            }
            Message::Scroll {
                scroll: Scroll::Smooth { dx, dy },
                ..
            } => ensure(dx.is_finite() && dy.is_finite(), "scrolling is not finite"),
            Message::Monitors { monitors } => {
                ensure(monitors.len() <= limits::MONITORS, "too many monitors")?;
                ensure(
                    monitors
                        .iter()
                        .all(|monitor| monitor.scale.is_finite() && monitor.scale > 0.0),
                    "a monitor scale is not a positive number",
                )
            }
            Message::ClipboardOffer { formats, .. }
            | Message::ClipboardOfferAged { formats, .. } => {
                ensure(
                    formats.len() <= limits::CLIPBOARD_FORMATS,
                    "too many clipboard formats",
                )?;
                ensure(
                    formats.iter().all(|format| format_ok(format)),
                    "a clipboard format name is too long",
                )
            }
            Message::ClipboardFetch { format, .. } => {
                ensure(format_ok(format), "a clipboard format name is too long")
            }
            Message::ClipboardRefused { reason, .. } => ensure(
                reason.len() <= limits::REASON_BYTES,
                "the refusal's reason is too long",
            ),
            Message::Leave { .. }
            | Message::Heartbeat { .. }
            | Message::Key { .. }
            | Message::Button { .. }
            | Message::Scroll { .. }
            | Message::Placement { .. }
            | Message::ScreenLocked => Ok(()),
        }
    }

    /// Whether a peer with [`CAP_DATAGRAMS`] may receive this as a datagram. Only input whose
    /// loss costs a little precision does: motion and smooth scrolling. Keys, buttons, wheel
    /// notches and crossings travel on the control stream, reliably and in order.
    pub fn may_travel_as_datagram(&self) -> bool {
        matches!(
            self,
            Message::Motion { .. }
                | Message::Scroll {
                    scroll: Scroll::Smooth { .. },
                    ..
                }
        )
    }

    /// The crossing an input message belongs to.
    pub fn epoch(&self) -> Option<u32> {
        match self {
            Message::Hello(_)
            | Message::ClipboardOffer { .. }
            | Message::ClipboardOfferAged { .. }
            | Message::ClipboardFetch { .. }
            | Message::ClipboardRefused { .. }
            | Message::Monitors { .. }
            | Message::Placement { .. }
            | Message::ScreenLocked => None,
            Message::Enter(enter) => Some(enter.epoch),
            Message::Leave { epoch }
            | Message::Return { epoch, .. }
            | Message::Heartbeat { epoch }
            | Message::Key { epoch, .. }
            | Message::Button { epoch, .. }
            | Message::Motion { epoch, .. }
            | Message::Scroll { epoch, .. } => Some(*epoch),
        }
    }
}

impl Transfer {
    /// Checks the transfer's size limit.
    pub fn check(&self) -> Result<(), Invalid> {
        match self {
            Transfer::ClipboardText { text } => ensure(
                text.len() <= limits::CLIPBOARD_TEXT_BYTES,
                "the clipboard text is too long",
            ),
            Transfer::ClipboardData { data, .. } => ensure(
                data.len() <= limits::CLIPBOARD_BYTES,
                "the clipboard data is too large",
            ),
        }
    }
}

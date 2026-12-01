//! The switching engine: which machine the pointer is on, and what crosses the wire.
//!
//! It is platform-neutral and driven by the clock its caller passes in. The agent feeds it
//! network events, desktop events and ticks; it answers with [`Command`]s for the desktop and
//! messages for peers. Three states cover a machine's role at any moment:
//!
//! - **Idle**: the pointer is here, and the desktop watches the edges that lead to peers.
//! - **Sending**: the pointer crossed to a peer; local input is captured and forwarded.
//! - **Receiving**: a peer's pointer is here; its input is injected.
//!
//! Every crossing carries a fresh epoch, so input from an earlier crossing is dropped. While a
//! crossing lasts, both sides send heartbeats: a silent receiver makes the sender take its
//! pointer back, and a silent sender makes the receiver release everything it holds, so a
//! pulled cable never leaves a key stuck down.
//!
//! A machine busy with another crossing answers a peer's `Enter` with `Return`, so that peer
//! takes its pointer back at once.
//!
//! A machine another one controls passes the pointer on when it leaves by an edge with a
//! machine beyond it: it **relays**, forwarding the controller's input to that machine, so in a
//! row of three the outer two reach each other through the middle one. Coming back, the pointer
//! lands on the middle machine again, still the controller's. When two machines cross into each other at the same moment,
//! the one with the larger key keeps its crossing and the other gives way.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use mkc_core::input::InputEvent;
use mkc_core::layout::Edge;
use mkc_net::Fingerprint;
use mkc_proto::message::{
    CAP_CLIPBOARD, CAP_CLIPBOARD_TEXT, CAP_DATAGRAMS, CAP_INPUT, CAP_LAYOUT, CAP_LOCK, Enter,
    Hello, Monitor,
};
use mkc_proto::{HidUsage, Message, Transfer};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

use crate::config::Align;
use crate::platform::{Command, Event};

mod clipboard;

pub use clipboard::{ClipboardSettings, FETCH_PATIENCE};

/// How often each side of an active crossing tells the other it is alive.
pub const HEARTBEAT: Duration = Duration::from_millis(250);
/// The silence after which a receiver releases everything its controller holds.
pub const RECEIVER_PATIENCE: Duration = Duration::from_secs(1);
/// The silence after which a sender takes its pointer back.
pub const SENDER_PATIENCE: Duration = Duration::from_millis(1500);
/// After the pointer arrives, pushes back against the edge it came through are ignored this
/// long, so the small rebound of a hand coming to rest does not send it straight back.
pub const RETURN_GUARD: Duration = Duration::from_millis(150);
/// After the pointer comes back, its edges ignore it this long, for the same reason.
pub const CROSS_GUARD: Duration = Duration::from_millis(150);

/// A connection to a peer, as the engine uses it.
pub trait PeerLink {
    fn id(&self) -> usize;
    fn hello(&self) -> &Hello;
    /// Queues a control message; false once the link is gone.
    fn send(&self, message: Message) -> bool;
    /// Sends motion or scrolling as a datagram, which a lost packet never holds back; anything
    /// else goes as [`send`](Self::send) would.
    fn send_datagram(&self, message: Message) -> bool {
        self.send(message)
    }
    fn send_transfer(&self, transfer: Transfer);
    /// The round-trip time, when the link measures it.
    fn rtt(&self) -> Option<Duration> {
        None
    }
}

impl PeerLink for mkc_net::Link {
    fn id(&self) -> usize {
        mkc_net::Link::id(self)
    }

    fn hello(&self) -> &Hello {
        mkc_net::Link::hello(self)
    }

    fn send(&self, message: Message) -> bool {
        mkc_net::Link::send(self, message)
    }

    fn send_datagram(&self, message: Message) -> bool {
        mkc_net::Link::send_datagram(self, message)
    }

    fn send_transfer(&self, transfer: Transfer) {
        mkc_net::Link::send_transfer(self, transfer);
    }

    fn rtt(&self) -> Option<Duration> {
        Some(mkc_net::Link::rtt(self))
    }
}

/// What the network tells the engine.
#[derive(Debug)]
pub enum NetInput<L> {
    Up {
        peer: Fingerprint,
        link: L,
    },
    Down {
        peer: Fingerprint,
        id: usize,
    },
    Message {
        peer: Fingerprint,
        id: usize,
        message: Message,
    },
    Transfer {
        peer: Fingerprint,
        id: usize,
        transfer: Transfer,
    },
}

/// Where the pointer is, as the tray and `mkc status` report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "where")]
pub enum Pointer {
    /// On this machine.
    Here,
    /// On the named peer.
    Away { peer: String },
    /// The named peer's pointer is on this machine.
    Visiting { peer: String },
}

/// A configured peer, as `mkc status` reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerState {
    pub name: String,
    /// The edge of this machine's desktop that leads to the peer.
    pub edge: String,
    pub connected: bool,
    /// The connection's round-trip time, while connected.
    pub round_trip_ms: Option<f64>,
    /// The peer's key, as `mkc id` prints it.
    #[serde(default)]
    pub fingerprint: String,
    /// The peer's OS, as its `Hello` said, while connected.
    #[serde(default)]
    pub os: Option<String>,
    /// The peer's monitors, as its `Hello` said, while connected.
    #[serde(default)]
    pub monitors: Vec<Monitor>,
    /// Why it cannot connect, when known: such as it no longer trusting this machine.
    #[serde(default)]
    pub problem: Option<String>,
}

/// A configured peer: who it is and which of this machine's edges leads to it.
#[derive(Debug, Clone)]
pub struct Peer {
    pub name: String,
    pub fingerprint: Fingerprint,
    pub edge: Edge,
    /// When the user placed it beyond `edge`, in seconds since the Unix epoch; 0 if unknown.
    pub since: u64,
    /// How its screen lines up with this machine's along that edge.
    pub align: Align,
}

/// How the pointer crosses to other machines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Switching {
    /// Pixels at each end of an edge that never cross.
    pub corner: u32,
    /// How long the pointer must push against an edge before it crosses.
    pub delay: Duration,
}

/// What a hotkey does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hotkey {
    /// Keeps the pointer on this machine, or lets it cross again.
    Lock,
    /// Sends the pointer to the next connected peer, and from the last one back here.
    Next,
    /// Sends the pointer to this peer.
    To(Fingerprint),
}

/// After a first push that waits, how long a second push may come and still cross.
const DELAY_WINDOW: Duration = Duration::from_millis(1500);

/// A peer's placement of this machine that is newer than this machine's own: this machine
/// should place `peer` beyond `edge`, as of `since`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub peer: Fingerprint,
    pub edge: Edge,
    pub since: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Idle,
    Sending {
        peer: Fingerprint,
        edge: Edge,
        epoch: u32,
        /// Where along `edge` the pointer left, for taking it back without a return point.
        entry: f32,
        heard: Instant,
        beat: Instant,
    },
    Receiving {
        peer: Fingerprint,
        /// The edge the pointer came in through, and goes back out through.
        edge: Edge,
        epoch: u32,
        /// Where along `edge` the pointer came in, for handing it back when this machine's own
        /// input takes over.
        entry: f32,
        /// When the pointer arrived.
        since: Instant,
        heard: Instant,
        beat: Instant,
        returned: bool,
        released: bool,
    },
    /// A peer's pointer, which came here, went on to another peer: its input goes there.
    Relaying {
        /// The controller, the edge its pointer came in through, and its crossing.
        from: Fingerprint,
        from_edge: Edge,
        from_epoch: u32,
        /// The peer the pointer went on to, this machine's edge that leads there, and the
        /// crossing this machine numbered for it.
        to: Fingerprint,
        to_edge: Edge,
        to_epoch: u32,
        heard_from: Instant,
        heard_to: Instant,
        beat: Instant,
    },
}

pub struct Engine<L> {
    peers: Vec<Peer>,
    links: HashMap<Fingerprint, L>,
    mode: Mode,
    epoch: u32,
    /// Whether this machine may send at all.
    sends: bool,
    release_keys: Vec<HidUsage>,
    /// Keys held in the captured input, for the release chord.
    held: Vec<HidUsage>,
    /// The last edges asked of the desktop, to skip repeats.
    watched: Option<Vec<Edge>>,
    /// The clipboard shared with the peers.
    clip: clipboard::Clipboard,
    /// When this machine's pointer last came back from a peer.
    came_back: Option<Instant>,
    /// This machine's key, which settles crossings two machines start at once.
    me: Option<Fingerprint>,
    /// Peers' monitors as they last said, when they changed since the peer's `Hello`.
    peer_monitors: HashMap<Fingerprint, Vec<Monitor>>,
    /// Peers' placements of this machine that are newer than this machine's own.
    placed: Vec<Placed>,
    /// What the desktop said does not work here.
    limitations: Vec<String>,
    /// Why peers cannot connect, when known.
    peer_problems: HashMap<Fingerprint, String>,
    /// How the pointer crosses.
    switching: Switching,
    /// A push against an edge that waits for the switching delay: which edge, and since when.
    pushing: Option<(Edge, Instant)>,
    /// The pointer stays here, whatever edge it meets.
    locked: bool,
    /// This machine's monitors, for the corners and for lining screens up.
    monitors: Vec<Monitor>,
    /// A peer locked its screen since the last look.
    lock_asked: bool,
    /// The hotkeys, each with the keys held together for it.
    hotkeys: Vec<(Hotkey, Vec<HidUsage>)>,
    /// Keys of a hotkey pressed while the pointer is away: neither they nor their releases go
    /// to the peer.
    swallowed: Vec<HidUsage>,
    commands: UnboundedSender<Command>,
    notes: Vec<String>,
}

impl<L: PeerLink> Engine<L> {
    /// An engine for `peers`. `sends` is false on a machine that only receives;
    /// `release_keys`, held together, take the pointer back.
    pub fn new(
        peers: Vec<Peer>,
        sends: bool,
        release_keys: Vec<HidUsage>,
        commands: UnboundedSender<Command>,
    ) -> Self {
        let mut engine = Self {
            peers,
            links: HashMap::new(),
            mode: Mode::Idle,
            // Each run numbers its crossings from somewhere new, so a peer that restarted never
            // mistakes the new numbers for the old.
            epoch: if cfg!(test) { 0 } else { random_u32() },
            sends,
            release_keys,
            held: Vec::new(),
            watched: None,
            clip: clipboard::Clipboard::default(),
            came_back: None,
            me: None,
            peer_monitors: HashMap::new(),
            placed: Vec::new(),
            limitations: Vec::new(),
            peer_problems: HashMap::new(),
            switching: Switching::default(),
            pushing: None,
            locked: false,
            monitors: Vec::new(),
            lock_asked: false,
            hotkeys: Vec::new(),
            swallowed: Vec::new(),
            commands,
            notes: Vec::new(),
        };
        if !cfg!(test) {
            engine.seed_clipboard(random_u32());
        }
        engine.update_watch();
        engine
    }

    /// Peers' placements of this machine newer than this machine's own, since the last call:
    /// the caller moves those peers to match, and gives the engine the new peers.
    pub fn take_placements(&mut self) -> Vec<Placed> {
        std::mem::take(&mut self.placed)
    }

    /// Tells `peer`, if connected, where this machine's user placed it.
    pub fn send_placement(&self, peer: &Fingerprint) {
        let Some(entry) = self.peers.iter().find(|entry| entry.fingerprint == *peer) else {
            return;
        };
        if let Some(link) = self.links.get(peer)
            && link.hello().supports(CAP_LAYOUT, 0)
        {
            link.send(Message::Placement {
                edge: entry.edge,
                since: entry.since,
            });
        }
    }

    /// Notes why `peer` cannot connect, until it does.
    pub fn peer_problem(&mut self, peer: Fingerprint, problem: String) {
        if self.peer_problems.get(&peer) != Some(&problem) {
            let name = self.name_or_key(&peer);
            self.note(format!("{name}: {problem}"));
            self.peer_problems.insert(peer, problem);
        }
    }

    /// Takes new hotkeys, and asks the desktop to report them.
    pub fn set_hotkeys(&mut self, hotkeys: Vec<(Hotkey, Vec<HidUsage>)>) {
        let hotkeys: Vec<_> = hotkeys
            .into_iter()
            .filter(|(_, keys)| !keys.is_empty())
            .collect();
        if hotkeys != self.hotkeys {
            let specs = hotkeys
                .iter()
                .map(|(hotkey, keys)| crate::platform::HotkeySpec {
                    description: match hotkey {
                        Hotkey::Lock => "Keep the pointer on this screen, or let it cross".into(),
                        Hotkey::Next => "Send the pointer to the next machine".into(),
                        Hotkey::To(peer) => {
                            format!("Send the pointer to {}", self.name_or_key(peer))
                        }
                    },
                    keys: keys.clone(),
                })
                .collect();
            self.command(Command::Hotkeys(specs));
            self.hotkeys = hotkeys;
        }
    }

    /// Does what `hotkey` asks.
    pub fn hotkey(&mut self, hotkey: Hotkey, now: Instant) {
        match hotkey {
            Hotkey::Lock => self.set_locked(!self.locked),
            Hotkey::Next => {
                // Here, then each connected peer by its edge, then here again.
                let order: Vec<Fingerprint> = Edge::ALL
                    .into_iter()
                    .filter_map(|edge| self.peer_at(edge))
                    .collect();
                let after = match self.mode {
                    Mode::Sending { peer, .. } => order
                        .iter()
                        .position(|known| *known == peer)
                        .map_or(0, |index| index + 1),
                    _ => 0,
                };
                match order.get(after) {
                    Some(&next) => self.go(next, now),
                    None => {
                        if let Mode::Sending { entry, .. } = self.mode {
                            self.note("a hotkey brought the pointer back".into());
                            self.finish_sending(entry, now);
                        }
                    }
                }
            }
            Hotkey::To(peer) => self.go(peer, now),
        }
    }

    /// Sends the pointer to `peer`: from here, or straight from the peer it is on.
    fn go(&mut self, peer: Fingerprint, now: Instant) {
        let Some(edge) = self
            .peers
            .iter()
            .find(|entry| entry.fingerprint == peer)
            .map(|entry| entry.edge)
        else {
            return;
        };
        if self.peer_at(edge) != Some(peer) || !self.sends {
            let name = self.name_or_key(&peer);
            self.note(format!("{name} is not connected, so the pointer stays"));
            return;
        }
        match self.mode {
            Mode::Idle => self.cross(peer, edge, 0.5, None, now),
            Mode::Sending {
                peer: current,
                epoch,
                ..
            } if current != peer => {
                // The capture goes on; only the machine receiving it changes.
                if let Some(link) = self.links.get(&current) {
                    link.send(Message::Leave { epoch });
                }
                self.epoch = self.epoch.wrapping_add(1);
                let epoch = self.epoch;
                let enter = Message::Enter(Enter {
                    epoch,
                    edge: edge.opposite(),
                    fraction: 0.5,
                    keys: Vec::new(),
                    buttons: Vec::new(),
                    locks: None,
                });
                if !self.links[&peer].send(enter) {
                    // The old peer let go already: the pointer comes back here.
                    if let Mode::Sending { entry, .. } = self.mode {
                        self.finish_sending(entry, now);
                    }
                    return;
                }
                self.mode = Mode::Sending {
                    peer,
                    edge,
                    epoch,
                    entry: 0.5,
                    heard: now,
                    beat: now,
                };
                let name = self.name_or_key(&peer);
                self.note(format!("a hotkey moved the pointer on to {name}"));
            }
            _ => {}
        }
    }

    /// Tells the peers that this machine's screen was locked.
    pub fn screen_locked(&mut self) {
        for link in self.links.values() {
            if link.hello().supports(CAP_LOCK, 0) {
                link.send(Message::ScreenLocked);
            }
        }
    }

    /// Whether a peer locked its screen since the last call.
    pub fn take_lock_asked(&mut self) -> bool {
        std::mem::take(&mut self.lock_asked)
    }

    /// Takes new switching settings while running.
    pub fn set_switching(&mut self, switching: Switching) {
        self.switching = switching;
        self.pushing = None;
    }

    /// Tells the engine this machine's monitors.
    pub fn set_monitors(&mut self, monitors: Vec<Monitor>) {
        self.monitors = monitors;
    }

    /// Keeps the pointer on this machine, whatever edge it meets, or lets it cross again.
    pub fn set_locked(&mut self, locked: bool) {
        if self.locked != locked {
            self.locked = locked;
            self.note(if locked {
                "the pointer is kept on this machine".to_owned()
            } else {
                "the pointer crosses to other machines again".to_owned()
            });
        }
    }

    /// Whether the pointer is kept on this machine.
    pub fn locked(&self) -> bool {
        self.locked
    }

    /// Sends the pointer to `name` at once, as though it crossed the edge leading there, at its
    /// middle. False if it cannot go: it is not connected, or the pointer is elsewhere.
    pub fn switch_to(&mut self, name: &str, now: Instant) -> bool {
        let Some(peer) = self
            .peers
            .iter()
            .find(|peer| peer.name.eq_ignore_ascii_case(name))
        else {
            return false;
        };
        let (fingerprint, edge) = (peer.fingerprint, peer.edge);
        if self.mode != Mode::Idle || !self.sends || self.peer_at(edge) != Some(fingerprint) {
            return false;
        }
        self.cross(fingerprint, edge, 0.5, None, now);
        true
    }

    /// Takes new release keys while running.
    pub fn set_release_keys(&mut self, keys: Vec<HidUsage>) {
        self.release_keys = keys;
    }

    /// What the desktop said does not work here, for as long as mkc runs.
    pub fn limitations(&self) -> Vec<String> {
        self.limitations.clone()
    }

    /// Tells the engine this machine's key, which settles crossings started at once.
    pub fn set_identity(&mut self, me: Fingerprint) {
        self.me = Some(me);
    }

    /// Takes new peers while running: peers may come, go or move to another edge. A peer that
    /// goes is disconnected here, which ends any crossing with it as a lost connection does.
    pub fn set_peers(&mut self, peers: Vec<Peer>, now: Instant) {
        let gone: Vec<(Fingerprint, usize)> = self
            .links
            .iter()
            .filter(|(known, _)| !peers.iter().any(|peer| peer.fingerprint == **known))
            .map(|(known, link)| (*known, link.id()))
            .collect();
        for (peer, id) in gone {
            self.on_net(NetInput::Down { peer, id }, now);
        }
        self.peers = peers;
        if self.sends {
            let edges = Edge::ALL
                .into_iter()
                .filter(|edge| self.peers.iter().any(|peer| peer.edge == *edge))
                .collect();
            self.command(Command::Edges(edges));
        }
        self.update_watch();
    }

    /// Where the pointer is.
    pub fn pointer(&self) -> Pointer {
        match self.mode {
            Mode::Idle => Pointer::Here,
            Mode::Sending { peer, .. } => Pointer::Away {
                peer: self.name_or_key(&peer),
            },
            Mode::Receiving { peer, .. } | Mode::Relaying { from: peer, .. } => Pointer::Visiting {
                peer: self.name_or_key(&peer),
            },
        }
    }

    /// Each configured peer's connection.
    pub fn peer_states(&self) -> Vec<PeerState> {
        self.peers
            .iter()
            .map(|peer| {
                let link = self.links.get(&peer.fingerprint);
                PeerState {
                    name: peer.name.clone(),
                    edge: crate::config::edge_name(peer.edge).to_owned(),
                    connected: link.is_some(),
                    round_trip_ms: link
                        .and_then(PeerLink::rtt)
                        .map(|rtt| rtt.as_secs_f64() * 1000.0),
                    fingerprint: peer.fingerprint.to_string(),
                    os: link.map(|link| link.hello().os.clone()),
                    monitors: link
                        .map(|link| {
                            self.peer_monitors
                                .get(&peer.fingerprint)
                                .cloned()
                                .unwrap_or_else(|| link.hello().monitors.clone())
                        })
                        .unwrap_or_default(),
                    problem: self.peer_problems.get(&peer.fingerprint).cloned(),
                }
            })
            .collect()
    }

    /// The log lines gathered since the last call.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    pub fn on_net(&mut self, input: NetInput<L>, now: Instant) {
        match input {
            NetInput::Up { peer, link } => {
                let Some(name) = self.name(&peer) else {
                    self.note(format!(
                        "ignored a link from {peer}, which no peer entry names"
                    ));
                    return;
                };
                let hello = link.hello();
                self.note(format!(
                    "connected to {name} (\"{}\", {} mkc {}){}",
                    hello.name,
                    hello.os,
                    hello.version,
                    round_trip(&link)
                ));
                if hello.supports(CAP_CLIPBOARD_TEXT, 0) && !hello.supports(CAP_CLIPBOARD, 0) {
                    self.note(format!(
                        "{name} runs an older mkc, which cannot share this clipboard: update it"
                    ));
                }
                self.links.insert(peer, link);
                self.peer_monitors.remove(&peer);
                self.peer_problems.remove(&peer);
                // A peer back from sleep, or new, gets the latest copy made here.
                self.offer_local(&peer, now);
                // Each side says where its user put the other; the newer placement wins.
                self.send_placement(&peer);
                self.update_watch();
            }
            NetInput::Down { peer, id } => {
                if self.links.get(&peer).is_none_or(|link| link.id() != id) {
                    return;
                }
                self.links.remove(&peer);
                let name = self.name_or_key(&peer);
                self.note(format!("lost the connection to {name}"));
                self.fail_fetches(Some(peer));
                match self.mode {
                    Mode::Sending {
                        peer: target,
                        edge,
                        entry,
                        ..
                    } if target == peer => {
                        self.command(Command::Uncapture {
                            edge,
                            fraction: entry,
                        });
                        self.mode = Mode::Idle;
                        self.came_back = Some(now);
                    }
                    Mode::Receiving {
                        peer: controller, ..
                    } if controller == peer => self.end_receiving(),
                    Mode::Relaying { to, .. } if to == peer => self.relay_back(0.5, now),
                    Mode::Relaying {
                        from, to, to_epoch, ..
                    } if from == peer => {
                        if let Some(link) = self.links.get(&to) {
                            link.send(Message::Leave { epoch: to_epoch });
                        }
                        self.mode = Mode::Idle;
                    }
                    _ => {}
                }
                self.update_watch();
            }
            NetInput::Message { peer, id, message } => {
                if self.is_current(&peer, id) {
                    self.on_message(peer, message, now);
                }
            }
            NetInput::Transfer { peer, id, transfer } => {
                if !self.is_current(&peer, id) {
                    return;
                }
                match transfer {
                    Transfer::ClipboardText { .. } => {
                        let name = self.name_or_key(&peer);
                        self.note(format!(
                            "ignored text copied on {name}, which runs an older mkc: update it to share the clipboard"
                        ));
                    }
                    Transfer::ClipboardData { request, data } => {
                        self.fetch_answered(peer, request, Ok(data), now);
                    }
                }
            }
        }
    }

    fn on_message(&mut self, peer: Fingerprint, message: Message, now: Instant) {
        match message {
            Message::Hello(_) => {}
            Message::Enter(enter) => self.on_enter(peer, enter, now),
            Message::ClipboardOffer { serial, formats } => {
                self.offer_received(peer, serial, &formats, now);
            }
            Message::ClipboardFetch {
                request,
                serial,
                format,
                max,
            } => self.fetch_received(peer, request, serial, format, max, now),
            Message::ClipboardOfferAged {
                serial,
                formats,
                age_ms,
            } => {
                let copied = now.checked_sub(Duration::from_millis(age_ms));
                self.offer_received_aged(peer, serial, &formats, copied, now);
            }
            Message::ClipboardRefused { request, reason } => {
                self.fetch_answered(peer, request, Err(reason), now);
            }
            Message::Monitors { monitors } => {
                let name = self.name_or_key(&peer);
                self.note(format!(
                    "{name}'s monitors changed: {}",
                    described(&monitors)
                ));
                self.peer_monitors.insert(peer, monitors);
            }
            Message::ScreenLocked => {
                let name = self.name_or_key(&peer);
                self.note(format!("{name} locked its screen"));
                self.lock_asked = true;
            }
            Message::Placement { edge, since } => {
                // The peer's `edge` leads here, so the peer sits beyond the opposite one.
                let edge = edge.opposite();
                if let Some(entry) = self.peers.iter().find(|entry| entry.fingerprint == peer)
                    && entry.edge != edge
                    && since > entry.since
                {
                    let name = entry.name.clone();
                    self.note(format!(
                        "{name} was moved there: it now sits beyond the {edge:?} edge here too"
                    ));
                    self.placed.retain(|placed| placed.peer != peer);
                    self.placed.push(Placed { peer, edge, since });
                }
            }
            Message::Leave { epoch } => {
                if let Mode::Relaying {
                    from,
                    from_epoch,
                    to,
                    to_epoch,
                    ..
                } = self.mode
                    && from == peer
                    && from_epoch == epoch
                {
                    if let Some(link) = self.links.get(&to) {
                        link.send(Message::Leave { epoch: to_epoch });
                    }
                    let name = self.name_or_key(&peer);
                    self.note(format!(
                        "{name}'s pointer left, from where it was passed on"
                    ));
                    self.mode = Mode::Idle;
                    self.update_watch();
                    return;
                }
                if let Mode::Receiving {
                    peer: controller,
                    epoch: current,
                    ..
                } = self.mode
                    && controller == peer
                    && current == epoch
                {
                    let name = self.name_or_key(&peer);
                    self.note(format!("{name}'s pointer left"));
                    self.end_receiving();
                }
            }
            Message::Return { epoch, fraction } => {
                if let Mode::Relaying { to, to_epoch, .. } = self.mode
                    && to == peer
                    && to_epoch == epoch
                {
                    let name = self.name_or_key(&peer);
                    self.note(format!("the pointer passed on came back from {name}"));
                    self.relay_back(fraction, now);
                    return;
                }
                if let Mode::Sending {
                    peer: target,
                    epoch: current,
                    ..
                } = self.mode
                    && target == peer
                    && current == epoch
                {
                    let name = self.name_or_key(&peer);
                    self.note(format!("the pointer came back from {name}"));
                    let edge = match self.mode {
                        Mode::Sending { edge, .. } => edge,
                        _ => Edge::Left,
                    };
                    let fraction = self.back_from_peer(&peer, edge, fraction);
                    self.finish_sending(fraction, now);
                }
            }
            Message::Heartbeat { epoch } => match &mut self.mode {
                Mode::Relaying {
                    from,
                    from_epoch,
                    heard_from,
                    ..
                } if *from == peer && *from_epoch == epoch => *heard_from = now,
                Mode::Relaying {
                    to,
                    to_epoch,
                    heard_to,
                    ..
                } if *to == peer && *to_epoch == epoch => *heard_to = now,
                Mode::Sending {
                    peer: target,
                    epoch: current,
                    heard,
                    ..
                } if *target == peer && *current == epoch => *heard = now,
                Mode::Receiving {
                    peer: controller,
                    epoch: current,
                    heard,
                    ..
                } if *controller == peer && *current == epoch => *heard = now,
                _ => {}
            },
            input => {
                if let Mode::Relaying {
                    from,
                    from_epoch,
                    to,
                    to_epoch,
                    heard_from,
                    ..
                } = &mut self.mode
                {
                    if *from != peer || input.epoch() != Some(*from_epoch) {
                        return;
                    }
                    *heard_from = now;
                    let (to, to_epoch) = (*to, *to_epoch);
                    if let (Some(link), Some(message)) =
                        (self.links.get(&to), with_epoch(&input, to_epoch))
                    {
                        if message.may_travel_as_datagram()
                            && link.hello().supports(CAP_DATAGRAMS, 0)
                        {
                            link.send_datagram(message);
                        } else {
                            link.send(message);
                        }
                    }
                    return;
                }
                let Mode::Receiving {
                    peer: controller,
                    epoch,
                    heard,
                    released,
                    ..
                } = &mut self.mode
                else {
                    return;
                };
                if *controller != peer || input.epoch() != Some(*epoch) {
                    return;
                }
                *heard = now;
                *released = false;
                if let Some(event) = InputEvent::from_message(&input) {
                    self.command(Command::Inject(event));
                }
            }
        }
    }

    fn on_enter(&mut self, peer: Fingerprint, enter: Enter, now: Instant) {
        let name = self.name_or_key(&peer);
        match self.mode {
            Mode::Sending {
                peer: target,
                edge,
                epoch,
                entry,
                ..
            } if target == peer && self.me.is_some_and(|me| me < peer) => {
                // Both machines crossed into each other at once; the larger key keeps its
                // crossing, so this one gives way and takes the other's pointer.
                self.note(format!(
                    "{name} crossed here as this pointer crossed there; {name}'s goes first"
                ));
                if let Some(link) = self.links.get(&peer) {
                    link.send(Message::Leave { epoch });
                }
                self.command(Command::Uncapture {
                    edge,
                    fraction: entry,
                });
                self.held.clear();
            }
            Mode::Sending { .. } => {
                // This machine's own pointer is elsewhere: the other machine takes its pointer
                // back at once.
                self.note(format!(
                    "turned {name}'s pointer back while sending this one's"
                ));
                self.turn_back(peer, &enter);
                return;
            }
            Mode::Receiving {
                peer: controller, ..
            } if controller != peer => {
                self.note(format!(
                    "turned {name}'s pointer back while another machine's is here"
                ));
                self.turn_back(peer, &enter);
                return;
            }
            Mode::Receiving { .. } => self.command(Command::ReleaseAll),
            Mode::Relaying { .. } => {
                self.note(format!(
                    "turned {name}'s pointer back while passing another machine's on"
                ));
                self.turn_back(peer, &enter);
                return;
            }
            Mode::Idle => {}
        }
        self.mode = Mode::Receiving {
            peer,
            edge: enter.edge,
            epoch: enter.epoch,
            entry: enter.fraction,
            since: now,
            heard: now,
            beat: now,
            returned: false,
            released: false,
        };
        // Place the pointer first: on some desktops, unwatching the edges takes a while.
        self.command(Command::Enter {
            edge: enter.edge,
            fraction: enter.fraction,
            keys: enter.keys,
            buttons: enter.buttons,
            locks: enter.locks,
        });
        self.watch(Vec::new());
        self.note(format!(
            "{name}'s pointer arrived through the {:?} edge",
            enter.edge
        ));
    }

    pub fn on_platform(&mut self, event: Event, now: Instant) {
        match event {
            Event::EdgeHit {
                edge,
                fraction,
                locks,
            } => {
                let resting = self
                    .came_back
                    .is_some_and(|at| now.duration_since(at) < CROSS_GUARD);
                let target = (self.sends && !resting && !self.locked)
                    .then(|| self.peer_at(edge))
                    .flatten();
                let (Mode::Idle, Some(peer)) = (self.mode, target) else {
                    self.command(Command::Decline { edge, fraction });
                    return;
                };
                if self.in_corner(edge, fraction) || self.waits(edge, now) {
                    self.command(Command::Decline { edge, fraction });
                    return;
                }
                self.cross(peer, edge, fraction, locks, now);
            }
            Event::Input(input) => {
                let Mode::Sending {
                    peer, epoch, entry, ..
                } = self.mode
                else {
                    return;
                };
                if let InputEvent::Key { key, pressed } = input {
                    if !pressed && self.swallowed.contains(&key) {
                        self.swallowed.retain(|swallowed| *swallowed != key);
                        self.held.retain(|held| *held != key);
                        return;
                    }
                    if pressed {
                        if !self.held.contains(&key) {
                            self.held.push(key);
                        }
                        // A hotkey's last key acts here, and goes no further.
                        let hotkey = self
                            .hotkeys
                            .iter()
                            .find(|(_, keys)| {
                                keys.contains(&key)
                                    && keys.iter().all(|key| self.held.contains(key))
                            })
                            .map(|(hotkey, _)| *hotkey);
                        if let Some(hotkey) = hotkey {
                            self.swallowed.push(key);
                            self.hotkey(hotkey, now);
                            return;
                        }
                        if !self.release_keys.is_empty()
                            && self.release_keys.iter().all(|key| self.held.contains(key))
                        {
                            self.note("the release keys took the pointer back".into());
                            self.finish_sending(entry, now);
                            return;
                        }
                    } else {
                        self.held.retain(|held| *held != key);
                    }
                }
                if let Some(link) = self.links.get(&peer) {
                    let message = input.to_message(epoch);
                    // A lost motion is better skipped than waited for: what follows it moves on.
                    if message.may_travel_as_datagram() && link.hello().supports(CAP_DATAGRAMS, 0) {
                        link.send_datagram(message);
                    } else {
                        link.send(message);
                    }
                }
            }
            Event::CaptureEnded => {
                if let Mode::Sending { peer, epoch, .. } = self.mode {
                    if let Some(link) = self.links.get(&peer) {
                        link.send(Message::Leave { epoch });
                    }
                    self.mode = Mode::Idle;
                    self.came_back = Some(now);
                    self.note("the desktop ended the capture".into());
                    self.update_watch();
                }
            }
            Event::PointerExit { edge, fraction } => {
                // Out by another edge with a machine beyond it: the pointer goes on there.
                if let Mode::Receiving {
                    peer,
                    edge: entry,
                    epoch,
                    since,
                    ..
                } = self.mode
                    && edge != entry
                    && now.duration_since(since) >= RETURN_GUARD
                    && let Some(next) = self.peer_at(edge).filter(|next| *next != peer)
                {
                    self.relay(peer, entry, epoch, next, edge, fraction, now);
                    return;
                }
                if let Mode::Receiving {
                    peer,
                    edge: entry,
                    epoch,
                    since,
                    returned,
                    ..
                } = &mut self.mode
                    && edge == *entry
                    && !*returned
                    && now.duration_since(*since) >= RETURN_GUARD
                {
                    *returned = true;
                    let (peer, epoch) = (*peer, *epoch);
                    if let Some(link) = self.links.get(&peer) {
                        link.send(Message::Return { epoch, fraction });
                    }
                }
            }
            Event::ClipboardChanged { token, formats } => {
                self.clipboard_changed(token, &formats, now);
            }
            Event::ClipboardRead { read, data } => self.clipboard_read(read, data, now),
            Event::PasteWanted { paste, format } => self.paste_wanted(paste, format, now),
            Event::LocalInput => {
                if let Mode::Relaying {
                    from,
                    from_epoch,
                    to,
                    to_epoch,
                    ..
                } = self.mode
                {
                    // This machine's own user wants it: both crossings end.
                    if let Some(link) = self.links.get(&to) {
                        link.send(Message::Leave { epoch: to_epoch });
                    }
                    if let Some(link) = self.links.get(&from) {
                        link.send(Message::Return {
                            epoch: from_epoch,
                            fraction: 0.5,
                        });
                    }
                    self.note("this machine's own input took control back".into());
                    self.mode = Mode::Idle;
                    self.update_watch();
                    return;
                }
                if let Mode::Receiving {
                    peer, epoch, entry, ..
                } = self.mode
                {
                    if let Some(link) = self.links.get(&peer) {
                        link.send(Message::Return {
                            epoch,
                            fraction: entry,
                        });
                    }
                    let name = self.name_or_key(&peer);
                    self.note(format!(
                        "this machine's own input took control back from {name}"
                    ));
                    self.end_receiving();
                }
            }
            Event::Problem(problem) => self.note(problem),
            Event::Hotkey(index) => {
                if let Some(hotkey) = self.hotkeys.get(index).map(|(hotkey, _)| *hotkey) {
                    self.hotkey(hotkey, now);
                }
            }
            Event::Limitation(limitation) => {
                self.note(limitation.clone());
                if !self.limitations.contains(&limitation) {
                    self.limitations.push(limitation);
                }
            }
            Event::Monitors(monitors) => {
                self.note(format!("the monitors changed: {}", described(&monitors)));
                self.monitors.clone_from(&monitors);
                for link in self.links.values() {
                    if link.hello().supports(CAP_LAYOUT, 0) {
                        link.send(Message::Monitors {
                            monitors: monitors.clone(),
                        });
                    }
                }
            }
        }
    }

    /// Sends the pointer to `peer` through `edge`, at `fraction` along it.
    fn cross(
        &mut self,
        peer: Fingerprint,
        edge: Edge,
        fraction: f32,
        locks: Option<mkc_proto::message::Locks>,
        now: Instant,
    ) {
        self.pushing = None;
        self.epoch = self.epoch.wrapping_add(1);
        let epoch = self.epoch;
        let enter = Message::Enter(Enter {
            epoch,
            edge: edge.opposite(),
            fraction: self.along_peer(&peer, edge, fraction),
            keys: Vec::new(),
            buttons: Vec::new(),
            locks,
        });
        if !self.links[&peer].send(enter) {
            self.command(Command::Decline { edge, fraction });
            return;
        }
        self.command(Command::Capture { edge });
        self.held.clear();
        self.mode = Mode::Sending {
            peer,
            edge,
            epoch,
            entry: fraction,
            heard: now,
            beat: now,
        };
        let name = self.name_or_key(&peer);
        let round_trip = round_trip(&self.links[&peer]);
        self.note(format!("the pointer crossed to {name}{round_trip}"));
    }

    /// Whether `fraction` along `edge` lies in a corner kept from crossing.
    fn in_corner(&self, edge: Edge, fraction: f32) -> bool {
        let corner = f64::from(self.switching.corner);
        if corner <= 0.0 {
            return false;
        }
        let Some(length) = edge_length(&self.monitors, edge) else {
            return false;
        };
        let along = f64::from(fraction) * length;
        along < corner || length - along < corner
    }

    /// Whether a push against `edge` must wait for the switching delay: the first push waits,
    /// and one that comes after the delay, while the first is recent, crosses.
    fn waits(&mut self, edge: Edge, now: Instant) -> bool {
        let delay = self.switching.delay;
        if delay.is_zero() {
            return false;
        }
        match self.pushing {
            Some((pushed, since)) if pushed == edge && now.duration_since(since) < delay => true,
            Some((pushed, since))
                if pushed == edge && now.duration_since(since) <= delay + DELAY_WINDOW =>
            {
                false
            }
            _ => {
                self.pushing = Some((edge, now));
                true
            }
        }
    }

    /// The point `fraction` along this machine's `edge`, as a fraction along `peer`'s screen
    /// on the other side, as the peer's alignment lines the two up.
    fn along_peer(&self, peer: &Fingerprint, edge: Edge, fraction: f32) -> f32 {
        match self.lengths(peer, edge) {
            Some((align, mine, theirs)) => {
                let offset = offset(align, mine, theirs);
                (((f64::from(fraction) * mine - offset) / theirs).clamp(0.0, 1.0)) as f32
            }
            None => fraction,
        }
    }

    /// The other way round: `fraction` along `peer`'s screen, along this machine's `edge`.
    fn back_from_peer(&self, peer: &Fingerprint, edge: Edge, fraction: f32) -> f32 {
        match self.lengths(peer, edge) {
            Some((align, mine, theirs)) => {
                let offset = offset(align, mine, theirs);
                (((f64::from(fraction) * theirs + offset) / mine).clamp(0.0, 1.0)) as f32
            }
            None => fraction,
        }
    }

    /// The peer's alignment, and the lengths of the two screens along `edge`, when lining them
    /// up does anything.
    fn lengths(&self, peer: &Fingerprint, edge: Edge) -> Option<(Align, f64, f64)> {
        let align = self
            .peers
            .iter()
            .find(|entry| entry.fingerprint == *peer)?
            .align;
        if align == Align::Stretch {
            return None;
        }
        let theirs = self.peer_monitors.get(peer).cloned().or_else(|| {
            self.links
                .get(peer)
                .map(|link| link.hello().monitors.clone())
        })?;
        Some((
            align,
            edge_length(&self.monitors, edge)?,
            edge_length(&theirs, edge.opposite())?,
        ))
    }

    /// Answers a crossing this machine cannot take with `Return`, so `peer` takes its pointer
    /// back where it left rather than waiting for silence.
    fn turn_back(&self, peer: Fingerprint, enter: &Enter) {
        if let Some(link) = self.links.get(&peer) {
            link.send(Message::Return {
                epoch: enter.epoch,
                fraction: enter.fraction,
            });
        }
    }

    /// Passes the pointer of `from`, which came in through `from_edge` in crossing
    /// `from_epoch`, on to `to`, beyond this machine's `to_edge`, at `fraction` along it.
    #[expect(clippy::too_many_arguments, reason = "the two crossings a relay joins")]
    fn relay(
        &mut self,
        from: Fingerprint,
        from_edge: Edge,
        from_epoch: u32,
        to: Fingerprint,
        to_edge: Edge,
        fraction: f32,
        now: Instant,
    ) {
        self.epoch = self.epoch.wrapping_add(1);
        let to_epoch = self.epoch;
        let enter = Message::Enter(Enter {
            epoch: to_epoch,
            edge: to_edge.opposite(),
            fraction: self.along_peer(&to, to_edge, fraction),
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        });
        if !self.links.get(&to).is_some_and(|link| link.send(enter)) {
            return;
        }
        // The pointer is not here any more: nothing stays pressed, and no more is injected.
        self.command(Command::ReleaseAll);
        self.command(Command::Leave);
        self.mode = Mode::Relaying {
            from,
            from_edge,
            from_epoch,
            to,
            to_edge,
            to_epoch,
            heard_from: now,
            heard_to: now,
            beat: now,
        };
        let (from_name, to_name) = (self.name_or_key(&from), self.name_or_key(&to));
        self.note(format!("passed {from_name}'s pointer on to {to_name}"));
    }

    /// The pointer passed on comes back here, at `fraction` along the edge it left by, and is
    /// the controller's again.
    fn relay_back(&mut self, fraction: f32, now: Instant) {
        let Mode::Relaying {
            from,
            from_edge,
            from_epoch,
            to,
            to_edge,
            to_epoch,
            ..
        } = self.mode
        else {
            return;
        };
        // The machine beyond releases what it holds for the crossing that ends.
        if let Some(link) = self.links.get(&to) {
            link.send(Message::Leave { epoch: to_epoch });
        }
        let fraction = self.back_from_peer(&to, to_edge, fraction);
        self.mode = Mode::Receiving {
            peer: from,
            edge: from_edge,
            epoch: from_epoch,
            entry: fraction,
            since: now,
            heard: now,
            beat: now,
            returned: false,
            released: false,
        };
        self.command(Command::Enter {
            edge: to_edge,
            fraction,
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        });
    }

    /// Sends heartbeats and enforces the silences, at least every 50 ms.
    pub fn on_tick(&mut self, now: Instant) {
        self.clipboard_tick(now);
        match &mut self.mode {
            Mode::Idle => {}
            Mode::Relaying {
                from,
                from_epoch,
                to,
                to_epoch,
                heard_from,
                heard_to,
                beat,
                ..
            } => {
                let (from, from_epoch, to, to_epoch) = (*from, *from_epoch, *to, *to_epoch);
                if now.duration_since(*heard_from) > RECEIVER_PATIENCE {
                    // The controller went silent: the machine beyond releases what it holds.
                    if let Some(link) = self.links.get(&to) {
                        link.send(Message::Leave { epoch: to_epoch });
                    }
                    let name = self.name_or_key(&from);
                    self.note(format!(
                        "{name} went silent; its pointer passed on was released"
                    ));
                    self.mode = Mode::Idle;
                    self.update_watch();
                } else if now.duration_since(*heard_to) > SENDER_PATIENCE {
                    let name = self.name_or_key(&to);
                    self.note(format!(
                        "{name} stopped answering; the pointer is back here"
                    ));
                    self.relay_back(0.5, now);
                } else if now.duration_since(*beat) >= HEARTBEAT {
                    *beat = now;
                    for (peer, epoch) in [(from, from_epoch), (to, to_epoch)] {
                        if let Some(link) = self.links.get(&peer) {
                            link.send(Message::Heartbeat { epoch });
                        }
                    }
                }
            }
            Mode::Sending {
                peer,
                epoch,
                entry,
                heard,
                beat,
                ..
            } => {
                let (peer, epoch, entry) = (*peer, *epoch, *entry);
                if now.duration_since(*heard) > SENDER_PATIENCE {
                    let name = self.name_or_key(&peer);
                    self.note(format!(
                        "{name} stopped answering; the pointer is back here"
                    ));
                    self.finish_sending(entry, now);
                } else if now.duration_since(*beat) >= HEARTBEAT {
                    *beat = now;
                    if let Some(link) = self.links.get(&peer) {
                        link.send(Message::Heartbeat { epoch });
                    }
                }
            }
            Mode::Receiving {
                peer,
                epoch,
                heard,
                beat,
                released,
                ..
            } => {
                let (peer, epoch) = (*peer, *epoch);
                let silent = now.duration_since(*heard) > RECEIVER_PATIENCE && !*released;
                if silent {
                    *released = true;
                }
                let beating = now.duration_since(*beat) >= HEARTBEAT;
                if beating {
                    *beat = now;
                }
                if silent {
                    let name = self.name_or_key(&peer);
                    self.note(format!(
                        "{name} went silent; released every key and button it held"
                    ));
                    self.command(Command::ReleaseAll);
                }
                if beating && let Some(link) = self.links.get(&peer) {
                    link.send(Message::Heartbeat { epoch });
                }
            }
        }
    }

    /// Ends any crossing before the agent exits.
    pub fn shut_down(&mut self) {
        match self.mode {
            Mode::Sending { entry, .. } => self.finish_sending(entry, Instant::now()),
            Mode::Receiving { .. } => self.end_receiving(),
            Mode::Relaying {
                from,
                from_epoch,
                to,
                to_epoch,
                ..
            } => {
                if let Some(link) = self.links.get(&to) {
                    link.send(Message::Leave { epoch: to_epoch });
                }
                if let Some(link) = self.links.get(&from) {
                    link.send(Message::Return {
                        epoch: from_epoch,
                        fraction: 0.5,
                    });
                }
                self.mode = Mode::Idle;
            }
            Mode::Idle => {}
        }
        self.watch(Vec::new());
        // A paste waiting here would otherwise wait out its time.
        self.fail_fetches(None);
    }

    /// Ends the crossing this machine receives: releases what the controller held and stops
    /// watching for this machine's own input.
    fn end_receiving(&mut self) {
        self.command(Command::ReleaseAll);
        self.command(Command::Leave);
        self.mode = Mode::Idle;
        self.update_watch();
    }

    /// Takes the pointer back from the peer it crossed to, through the edge it left by, at
    /// `fraction` along it.
    fn finish_sending(&mut self, fraction: f32, now: Instant) {
        let Mode::Sending {
            peer, edge, epoch, ..
        } = self.mode
        else {
            return;
        };
        if let Some(link) = self.links.get(&peer) {
            link.send(Message::Leave { epoch });
        }
        self.command(Command::Uncapture { edge, fraction });
        self.mode = Mode::Idle;
        self.came_back = Some(now);
        self.held.clear();
        self.update_watch();
    }

    /// The connected peer at `edge` that accepts input.
    fn peer_at(&self, edge: Edge) -> Option<Fingerprint> {
        self.peers
            .iter()
            .filter(|peer| peer.edge == edge)
            .map(|peer| peer.fingerprint)
            .find(|peer| {
                self.links
                    .get(peer)
                    .is_some_and(|link| link.hello().supports(CAP_INPUT, 0))
            })
    }

    fn update_watch(&mut self) {
        if self.mode != Mode::Idle {
            return;
        }
        let mut edges: Vec<Edge> = if self.sends {
            Edge::ALL
                .into_iter()
                .filter(|&edge| self.peer_at(edge).is_some())
                .collect()
        } else {
            Vec::new()
        };
        edges.dedup();
        self.watch(edges);
    }

    fn watch(&mut self, edges: Vec<Edge>) {
        if self.watched.as_ref() != Some(&edges) {
            self.watched = Some(edges.clone());
            self.command(Command::Watch(edges));
        }
    }

    fn is_current(&self, peer: &Fingerprint, id: usize) -> bool {
        self.links.get(peer).is_some_and(|link| link.id() == id)
    }

    fn name(&self, peer: &Fingerprint) -> Option<String> {
        self.peers
            .iter()
            .find(|entry| entry.fingerprint == *peer)
            .map(|entry| entry.name.clone())
    }

    fn name_or_key(&self, peer: &Fingerprint) -> String {
        self.name(peer).unwrap_or_else(|| peer.to_string())
    }

    fn command(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    fn note(&mut self, note: String) {
        self.notes.push(note);
    }
}

/// An input message of one crossing, as one of crossing `epoch`.
fn with_epoch(message: &Message, epoch: u32) -> Option<Message> {
    Some(match message.clone() {
        Message::Key { key, pressed, .. } => Message::Key {
            epoch,
            key,
            pressed,
        },
        Message::Button {
            button, pressed, ..
        } => Message::Button {
            epoch,
            button,
            pressed,
        },
        Message::Motion { dx, dy, .. } => Message::Motion { epoch, dx, dy },
        Message::Scroll { scroll, .. } => Message::Scroll { epoch, scroll },
        _ => return None,
    })
}

/// How far along the longer screen the shorter one starts, for `align`.
fn offset(align: Align, mine: f64, theirs: f64) -> f64 {
    match align {
        Align::Stretch | Align::Start => 0.0,
        Align::Center => (mine - theirs) / 2.0,
        Align::End => mine - theirs,
    }
}

/// The length of `monitors`' desktop along `edge`, in logical pixels: its height for the left
/// and right edges, its width for the top and bottom.
fn edge_length(monitors: &[Monitor], edge: Edge) -> Option<f64> {
    let logical = |monitor: &Monitor| {
        let scale = f64::from(monitor.scale).max(0.1);
        (
            f64::from(monitor.x) / scale,
            f64::from(monitor.y) / scale,
            f64::from(monitor.width) / scale,
            f64::from(monitor.height) / scale,
        )
    };
    let boxes: Vec<_> = monitors.iter().map(logical).collect();
    let (low, high) = match edge {
        Edge::Left | Edge::Right => (
            boxes.iter().map(|b| b.1).fold(f64::INFINITY, f64::min),
            boxes
                .iter()
                .map(|b| b.1 + b.3)
                .fold(f64::NEG_INFINITY, f64::max),
        ),
        Edge::Top | Edge::Bottom => (
            boxes.iter().map(|b| b.0).fold(f64::INFINITY, f64::min),
            boxes
                .iter()
                .map(|b| b.0 + b.2)
                .fold(f64::NEG_INFINITY, f64::max),
        ),
    };
    (high > low).then_some(high - low)
}

/// Monitors, for a log line.
fn described(monitors: &[Monitor]) -> String {
    monitors
        .iter()
        .map(|monitor| {
            format!(
                "{}x{} at ({}, {})",
                monitor.width, monitor.height, monitor.x, monitor.y
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A number no earlier run is likely to have picked.
fn random_u32() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    hasher.finish() as u32
}

/// The link's round-trip time, as a note's suffix.
fn round_trip(link: &impl PeerLink) -> String {
    link.rtt()
        .map(|rtt| format!(", round trip {:.1} ms", rtt.as_secs_f64() * 1000.0))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;

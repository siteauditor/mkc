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

use std::collections::HashMap;
use std::time::{Duration, Instant};

use mkc_core::input::InputEvent;
use mkc_core::layout::Edge;
use mkc_net::Fingerprint;
use mkc_proto::message::{
    CAP_CLIPBOARD, CAP_CLIPBOARD_TEXT, CAP_DATAGRAMS, CAP_INPUT, Enter, Hello, Monitor,
};
use mkc_proto::{HidUsage, Message, Transfer};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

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
}

/// A configured peer: who it is and which of this machine's edges leads to it.
#[derive(Debug, Clone)]
pub struct Peer {
    pub name: String,
    pub fingerprint: Fingerprint,
    pub edge: Edge,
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
            epoch: 0,
            sends,
            release_keys,
            held: Vec::new(),
            watched: None,
            clip: clipboard::Clipboard::default(),
            came_back: None,
            commands,
            notes: Vec::new(),
        };
        engine.update_watch();
        engine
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
            Mode::Receiving { peer, .. } => Pointer::Visiting {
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
                        .map(|link| link.hello().monitors.clone())
                        .unwrap_or_default(),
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
            Message::ClipboardRefused { request, reason } => {
                self.fetch_answered(peer, request, Err(reason), now);
            }
            Message::Leave { epoch } => {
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
                    self.finish_sending(fraction, now);
                }
            }
            Message::Heartbeat { epoch } => match &mut self.mode {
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
            Mode::Sending { .. } => {
                // This machine's own pointer is elsewhere; without heartbeats from here, the
                // other machine soon takes its pointer back.
                self.note(format!("ignored {name}'s pointer while sending this one's"));
                return;
            }
            Mode::Receiving {
                peer: controller, ..
            } if controller != peer => {
                self.note(format!(
                    "ignored {name}'s pointer while another machine's is here"
                ));
                return;
            }
            Mode::Receiving { .. } => self.command(Command::ReleaseAll),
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
                let target = (self.sends && !resting)
                    .then(|| self.peer_at(edge))
                    .flatten();
                let (Mode::Idle, Some(peer)) = (self.mode, target) else {
                    self.command(Command::Decline { edge, fraction });
                    return;
                };
                self.epoch = self.epoch.wrapping_add(1);
                let epoch = self.epoch;
                let enter = Message::Enter(Enter {
                    epoch,
                    edge: edge.opposite(),
                    fraction,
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
            Event::Input(input) => {
                let Mode::Sending {
                    peer, epoch, entry, ..
                } = self.mode
                else {
                    return;
                };
                if let InputEvent::Key { key, pressed } = input {
                    if pressed {
                        if !self.held.contains(&key) {
                            self.held.push(key);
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
        }
    }

    /// Sends heartbeats and enforces the silences, at least every 50 ms.
    pub fn on_tick(&mut self, now: Instant) {
        self.clipboard_tick(now);
        match &mut self.mode {
            Mode::Idle => {}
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

/// The link's round-trip time, as a note's suffix.
fn round_trip(link: &impl PeerLink) -> String {
    link.rtt()
        .map(|rtt| format!(", round trip {:.1} ms", rtt.as_secs_f64() * 1000.0))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;

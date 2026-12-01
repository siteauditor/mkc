use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use mkc_core::input::InputEvent;
use mkc_core::layout::Edge;
use mkc_net::Fingerprint;
use mkc_proto::message::{Capability, Enter, Hello};
use mkc_proto::{HidUsage, Message, Transfer};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::{ClipboardSettings, Engine, NetInput, Peer, PeerLink, Pointer};
use crate::platform::{Command, Event};

#[derive(Clone)]
struct FakeLink {
    id: usize,
    hello: Hello,
    sent: Rc<RefCell<Vec<Message>>>,
    datagrams: Rc<RefCell<Vec<Message>>>,
    transfers: Rc<RefCell<Vec<Transfer>>>,
}

impl PeerLink for FakeLink {
    fn id(&self) -> usize {
        self.id
    }

    fn hello(&self) -> &Hello {
        &self.hello
    }

    fn send(&self, message: Message) -> bool {
        self.sent.borrow_mut().push(message);
        true
    }

    fn send_datagram(&self, message: Message) -> bool {
        self.datagrams.borrow_mut().push(message);
        true
    }

    fn send_transfer(&self, transfer: Transfer) {
        self.transfers.borrow_mut().push(transfer);
    }
}

fn hello() -> Hello {
    Hello {
        protocol: 0,
        name: "laptop".into(),
        os: "windows".into(),
        version: "0.1.0".into(),
        capabilities: vec![Capability::new("input", 0), Capability::new("clipboard", 0)],
        monitors: Vec::new(),
    }
}

struct Harness {
    engine: Engine<FakeLink>,
    commands: UnboundedReceiver<Command>,
    start: Instant,
    peer: Fingerprint,
    link: FakeLink,
}

const RELEASE: [HidUsage; 2] = [HidUsage::CONTROL_LEFT, HidUsage::ESCAPE];

impl Harness {
    /// An engine with one peer, "laptop", beyond the right edge, connected.
    fn new(sends: bool) -> Self {
        let peer = Fingerprint::of_public_key(b"laptop");
        let (commands_tx, commands) = unbounded_channel();
        let engine = Engine::new(
            vec![Peer {
                name: "laptop".into(),
                fingerprint: peer,
                edge: Edge::Right,
                since: 0,
                align: crate::config::Align::Stretch,
            }],
            sends,
            RELEASE.to_vec(),
            commands_tx,
        );
        let link = FakeLink {
            id: 1,
            hello: hello(),
            sent: Rc::default(),
            datagrams: Rc::default(),
            transfers: Rc::default(),
        };
        let mut harness = Self {
            engine,
            commands,
            start: Instant::now(),
            peer,
            link: link.clone(),
        };
        assert_eq!(harness.commands(), [Command::Watch(Vec::new())]);
        harness.net(NetInput::Up { peer, link });
        harness
    }

    fn at(&self, millis: u64) -> Instant {
        self.start + Duration::from_millis(millis)
    }

    fn net(&mut self, input: NetInput<FakeLink>) {
        let now = self.start;
        self.engine.on_net(input, now);
    }

    fn message(&mut self, message: Message, millis: u64) {
        let now = self.at(millis);
        let peer = self.peer;
        self.engine.on_net(
            NetInput::Message {
                peer,
                id: 1,
                message,
            },
            now,
        );
    }

    fn event(&mut self, event: Event, millis: u64) {
        let now = self.at(millis);
        self.engine.on_platform(event, now);
    }

    fn tick(&mut self, millis: u64) {
        let now = self.at(millis);
        self.engine.on_tick(now);
    }

    fn commands(&mut self) -> Vec<Command> {
        let mut commands = Vec::new();
        while let Ok(command) = self.commands.try_recv() {
            commands.push(command);
        }
        commands
    }

    fn sent(&self) -> Vec<Message> {
        std::mem::take(&mut *self.link.sent.borrow_mut())
    }

    fn cross_right(&mut self, millis: u64) {
        self.event(
            Event::EdgeHit {
                edge: Edge::Right,
                fraction: 0.25,
                locks: None,
            },
            millis,
        );
    }
}

fn key(key: HidUsage, pressed: bool) -> InputEvent {
    InputEvent::Key { key, pressed }
}

#[test]
fn a_connected_peer_arms_its_edge() {
    let mut harness = Harness::new(true);
    assert_eq!(harness.commands(), [Command::Watch(vec![Edge::Right])]);
    // A machine that only receives watches no edges.
    let mut receiver = Harness::new(false);
    assert_eq!(receiver.commands(), []);
}

#[test]
fn the_pointer_crosses_and_comes_back() {
    let mut harness = Harness::new(true);
    harness.commands();
    harness.cross_right(0);
    assert_eq!(
        harness.sent(),
        [Message::Enter(Enter {
            epoch: 1,
            edge: Edge::Left,
            fraction: 0.25,
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        })]
    );
    assert_eq!(harness.commands(), [Command::Capture { edge: Edge::Right }]);

    harness.event(Event::Input(key(HidUsage::KEY_A, true)), 10);
    assert_eq!(
        harness.sent(),
        [Message::Key {
            epoch: 1,
            key: HidUsage::KEY_A,
            pressed: true
        }]
    );

    // A return for another crossing changes nothing.
    harness.message(
        Message::Return {
            epoch: 9,
            fraction: 0.5,
        },
        20,
    );
    assert_eq!(harness.commands(), []);

    harness.message(
        Message::Return {
            epoch: 1,
            fraction: 0.75,
        },
        30,
    );
    assert_eq!(harness.sent(), [Message::Leave { epoch: 1 }]);
    assert_eq!(
        harness.commands(),
        [Command::Uncapture {
            edge: Edge::Right,
            fraction: 0.75
        }]
    );

    // The next crossing, once the edge has rested, has a new epoch.
    harness.cross_right(400);
    assert!(matches!(
        harness.sent()[0],
        Message::Enter(Enter { epoch: 2, .. })
    ));
}

#[test]
fn edges_without_a_connected_peer_are_declined() {
    let mut harness = Harness::new(true);
    harness.event(
        Event::EdgeHit {
            edge: Edge::Left,
            fraction: 0.5,
            locks: None,
        },
        0,
    );
    let commands = harness.commands();
    assert_eq!(
        commands.last(),
        Some(&Command::Decline {
            edge: Edge::Left,
            fraction: 0.5
        })
    );
    assert_eq!(harness.sent(), []);
}

#[test]
fn a_peers_pointer_is_received_and_sent_back() {
    let mut harness = Harness::new(true);
    harness.commands();
    harness.message(
        Message::Enter(Enter {
            epoch: 5,
            edge: Edge::Right,
            fraction: 0.5,
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        }),
        0,
    );
    assert_eq!(
        harness.commands(),
        [
            Command::Enter {
                edge: Edge::Right,
                fraction: 0.5,
                keys: Vec::new(),
                buttons: Vec::new(),
                locks: None,
            },
            Command::Watch(Vec::new())
        ]
    );

    harness.message(
        Message::Key {
            epoch: 5,
            key: HidUsage::KEY_A,
            pressed: true,
        },
        10,
    );
    // Input from an earlier crossing is dropped.
    harness.message(
        Message::Key {
            epoch: 4,
            key: HidUsage::KEY_B,
            pressed: true,
        },
        11,
    );
    assert_eq!(
        harness.commands(),
        [Command::Inject(key(HidUsage::KEY_A, true))]
    );

    // Just after arriving, a push back against the entry edge is the hand coming to rest.
    harness.event(
        Event::PointerExit {
            edge: Edge::Right,
            fraction: 0.3,
        },
        20,
    );
    assert_eq!(harness.sent(), []);

    // Later, it asks the peer to take the pointer back, once.
    for millis in [400, 401] {
        harness.event(
            Event::PointerExit {
                edge: Edge::Right,
                fraction: 0.3,
            },
            millis,
        );
    }
    // Other edges just stop the pointer.
    harness.event(
        Event::PointerExit {
            edge: Edge::Top,
            fraction: 0.3,
        },
        402,
    );
    assert_eq!(
        harness.sent(),
        [Message::Return {
            epoch: 5,
            fraction: 0.3
        }]
    );

    harness.message(Message::Leave { epoch: 5 }, 410);
    assert_eq!(
        harness.commands(),
        [
            Command::ReleaseAll,
            Command::Leave,
            Command::Watch(vec![Edge::Right])
        ]
    );
}

#[test]
fn the_edge_rests_after_the_pointer_comes_back() {
    let mut harness = Harness::new(true);
    harness.cross_right(0);
    harness.message(
        Message::Return {
            epoch: 1,
            fraction: 0.5,
        },
        100,
    );
    harness.commands();
    harness.sent();
    // A rebound onto the edge just after coming back does not cross again.
    harness.cross_right(200);
    assert_eq!(
        harness.commands(),
        [Command::Decline {
            edge: Edge::Right,
            fraction: 0.25
        }]
    );
    assert_eq!(harness.sent(), []);
    harness.cross_right(450);
    assert_eq!(harness.commands(), [Command::Capture { edge: Edge::Right }]);
}

#[test]
fn this_machines_own_input_takes_control_back() {
    let mut harness = Harness::new(true);
    harness.message(
        Message::Enter(Enter {
            epoch: 3,
            edge: Edge::Right,
            fraction: 0.6,
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        }),
        0,
    );
    harness.message(
        Message::Key {
            epoch: 3,
            key: HidUsage::SHIFT_LEFT,
            pressed: true,
        },
        100,
    );
    harness.commands();
    harness.sent();
    harness.event(Event::LocalInput, 500);
    // The peer takes its pointer back where it came from; everything it held is released.
    assert_eq!(
        harness.sent(),
        [Message::Return {
            epoch: 3,
            fraction: 0.6
        }]
    );
    assert_eq!(
        harness.commands(),
        [
            Command::ReleaseAll,
            Command::Leave,
            Command::Watch(vec![Edge::Right])
        ]
    );
    // Input still in flight from the peer is dropped.
    harness.message(
        Message::Key {
            epoch: 3,
            key: HidUsage::KEY_A,
            pressed: true,
        },
        510,
    );
    assert_eq!(harness.commands(), []);
}

#[test]
fn a_silent_sender_has_its_keys_released() {
    let mut harness = Harness::new(true);
    harness.message(
        Message::Enter(Enter {
            epoch: 1,
            edge: Edge::Right,
            fraction: 0.5,
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        }),
        0,
    );
    harness.message(
        Message::Key {
            epoch: 1,
            key: HidUsage::SHIFT_LEFT,
            pressed: true,
        },
        100,
    );
    harness.commands();
    // Heartbeats keep the crossing alive.
    for millis in (300..=1000).step_by(50) {
        harness.tick(millis);
        if millis == 600 {
            harness.message(Message::Heartbeat { epoch: 1 }, 600);
        }
    }
    assert_eq!(harness.commands(), []);
    let beats = harness
        .sent()
        .iter()
        .filter(|message| **message == Message::Heartbeat { epoch: 1 })
        .count();
    assert!(beats >= 3, "the receiver sent {beats} heartbeats");

    // A second of silence after the last heartbeat releases everything, once.
    harness.tick(1650);
    harness.tick(1700);
    assert_eq!(harness.commands(), [Command::ReleaseAll]);
}

#[test]
fn a_silent_receiver_gives_the_pointer_back() {
    let mut harness = Harness::new(true);
    harness.cross_right(0);
    harness.commands();
    harness.sent();
    harness.tick(250);
    assert_eq!(harness.sent(), [Message::Heartbeat { epoch: 1 }]);
    harness.message(Message::Heartbeat { epoch: 1 }, 300);
    harness.tick(1700);
    assert_eq!(harness.commands(), []);
    harness.tick(1850);
    // The pointer comes back where it left; the edge stays watched.
    assert_eq!(
        harness.commands(),
        [Command::Uncapture {
            edge: Edge::Right,
            fraction: 0.25
        }]
    );
    assert!(harness.sent().contains(&Message::Leave { epoch: 1 }));
}

#[test]
fn losing_the_link_ends_any_crossing() {
    let mut harness = Harness::new(true);
    harness.cross_right(0);
    harness.commands();
    let peer = harness.peer;
    harness.net(NetInput::Down { peer, id: 1 });
    assert_eq!(
        harness.commands(),
        [
            Command::Uncapture {
                edge: Edge::Right,
                fraction: 0.25
            },
            Command::Watch(Vec::new())
        ]
    );

    let mut harness = Harness::new(true);
    harness.message(
        Message::Enter(Enter {
            epoch: 1,
            edge: Edge::Right,
            fraction: 0.5,
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        }),
        0,
    );
    harness.commands();
    // A stale link's end changes nothing; the current one's releases everything.
    harness.net(NetInput::Down { peer, id: 7 });
    assert_eq!(harness.commands(), []);
    harness.net(NetInput::Down { peer, id: 1 });
    assert_eq!(harness.commands(), [Command::ReleaseAll, Command::Leave]);
}

#[test]
fn the_release_keys_take_the_pointer_back() {
    let mut harness = Harness::new(true);
    harness.cross_right(0);
    harness.commands();
    harness.sent();
    harness.event(Event::Input(key(HidUsage::CONTROL_LEFT, true)), 10);
    harness.event(Event::Input(key(HidUsage::ESCAPE, true)), 20);
    // The control press went over; the escape that completed the chord did not.
    assert_eq!(
        harness.sent(),
        [
            Message::Key {
                epoch: 1,
                key: HidUsage::CONTROL_LEFT,
                pressed: true
            },
            Message::Leave { epoch: 1 }
        ]
    );
    assert_eq!(
        harness.commands()[0],
        Command::Uncapture {
            edge: Edge::Right,
            fraction: 0.25
        }
    );
}

const TEXT: &str = "text/plain;charset=utf-8";
const PNG: &str = "image/png";

fn formats(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

impl Harness {
    fn transfer(&mut self, transfer: Transfer, millis: u64) {
        let now = self.at(millis);
        let peer = self.peer;
        self.engine.on_net(
            NetInput::Transfer {
                peer,
                id: 1,
                transfer,
            },
            now,
        );
    }

    fn transfers(&self) -> Vec<Transfer> {
        std::mem::take(&mut *self.link.transfers.borrow_mut())
    }
}

#[test]
fn a_copy_here_is_offered_and_read_only_when_the_peer_pastes() {
    let mut harness = Harness::new(true);
    harness.commands();
    harness.event(
        Event::ClipboardChanged {
            token: 7,
            formats: formats(&[TEXT, "application/x-private", PNG]),
        },
        0,
    );
    // Only the formats mkc shares are offered, and nothing is read yet.
    assert_eq!(
        harness.sent(),
        [Message::ClipboardOffer {
            serial: 1,
            formats: formats(&[TEXT, PNG]),
        }]
    );
    assert_eq!(harness.commands(), []);

    // The peer pastes the image: the clipboard is read for it, up to the smaller limit.
    harness.message(
        Message::ClipboardFetch {
            request: 4,
            serial: 1,
            format: PNG.into(),
            max: 1 << 20,
        },
        100,
    );
    assert_eq!(
        harness.commands(),
        [Command::ReadClipboard {
            read: 1,
            token: 7,
            format: PNG.into(),
            limit: 1 << 20,
        }]
    );
    harness.event(
        Event::ClipboardRead {
            read: 1,
            data: Ok(vec![1, 2, 3]),
        },
        120,
    );
    assert_eq!(
        harness.transfers(),
        [Transfer::ClipboardData {
            request: 4,
            data: vec![1, 2, 3],
        }]
    );

    // A failed read reaches the peer as a refusal.
    harness.message(
        Message::ClipboardFetch {
            request: 5,
            serial: 1,
            format: TEXT.into(),
            max: 1 << 20,
        },
        200,
    );
    harness.commands();
    harness.event(
        Event::ClipboardRead {
            read: 2,
            data: Err("busy".into()),
        },
        210,
    );
    assert_eq!(
        harness.sent(),
        [Message::ClipboardRefused {
            request: 5,
            reason: "busy".into(),
        }]
    );
}

#[test]
fn a_later_copy_or_a_secret_is_never_sent_for_an_earlier_offer() {
    let mut harness = Harness::new(true);
    harness.event(
        Event::ClipboardChanged {
            token: 1,
            formats: formats(&[TEXT]),
        },
        0,
    );
    // A password manager's copy is reported without formats: nothing is offered...
    harness.event(
        Event::ClipboardChanged {
            token: 2,
            formats: Vec::new(),
        },
        10,
    );
    harness.sent();
    harness.commands();
    // ...and a fetch for the earlier copy is refused rather than read.
    harness.message(
        Message::ClipboardFetch {
            request: 1,
            serial: 1,
            format: TEXT.into(),
            max: 1 << 20,
        },
        20,
    );
    assert_eq!(harness.commands(), []);
    assert!(matches!(
        harness.sent().as_slice(),
        [Message::ClipboardRefused { request: 1, .. }]
    ));
    // A format the copy lacks is refused too.
    harness.event(
        Event::ClipboardChanged {
            token: 3,
            formats: formats(&[TEXT]),
        },
        30,
    );
    harness.sent();
    harness.message(
        Message::ClipboardFetch {
            request: 2,
            serial: 2,
            format: PNG.into(),
            max: 1 << 20,
        },
        40,
    );
    assert_eq!(harness.commands(), []);
    assert!(matches!(
        harness.sent().as_slice(),
        [Message::ClipboardRefused { request: 2, .. }]
    ));
}

#[test]
fn a_peers_copy_is_fetched_when_pasted_here() {
    let mut harness = Harness::new(true);
    harness.commands();
    harness.message(
        Message::ClipboardOffer {
            serial: 9,
            formats: formats(&["text/html", "video/unknown"]),
        },
        0,
    );
    assert_eq!(
        harness.commands(),
        [Command::OfferClipboard(formats(&["text/html"]))]
    );
    harness.event(
        Event::PasteWanted {
            paste: 3,
            format: "text/html".into(),
        },
        2000,
    );
    let Message::ClipboardFetch {
        request,
        serial: 9,
        ref format,
        max,
    } = harness.sent()[0]
    else {
        panic!("no fetch");
    };
    assert_eq!((format.as_str(), max), ("text/html", 32 << 20));
    harness.transfer(
        Transfer::ClipboardData {
            request,
            data: b"<b>hi</b>".to_vec(),
        },
        2010,
    );
    assert_eq!(
        harness.commands(),
        [Command::Paste {
            paste: 3,
            data: Some(b"<b>hi</b>".to_vec()),
        }]
    );
    // A format the peer never offered fails at once.
    harness.event(
        Event::PasteWanted {
            paste: 4,
            format: PNG.into(),
        },
        2100,
    );
    assert_eq!(
        harness.commands(),
        [Command::Paste {
            paste: 4,
            data: None
        }]
    );
}

#[test]
fn a_paste_fails_on_refusal_silence_or_a_lost_peer() {
    let mut harness = Harness::new(true);
    harness.message(
        Message::ClipboardOffer {
            serial: 1,
            formats: formats(&[PNG]),
        },
        0,
    );
    harness.commands();
    let paste = |harness: &mut Harness, paste: u64, millis: u64| -> u32 {
        harness.event(
            Event::PasteWanted {
                paste,
                format: PNG.into(),
            },
            millis,
        );
        match harness.sent().as_slice() {
            [Message::ClipboardFetch { request, .. }] => *request,
            other => panic!("expected a fetch, got {other:?}"),
        }
    };
    let failed = |paste| Command::Paste { paste, data: None };

    let request = paste(&mut harness, 1, 1000);
    harness.message(
        Message::ClipboardRefused {
            request,
            reason: "changed".into(),
        },
        1010,
    );
    assert_eq!(harness.commands(), [failed(1)]);

    paste(&mut harness, 2, 2000);
    harness.tick(2000 + 29_000);
    assert_eq!(harness.commands(), []);
    harness.tick(2000 + 30_100);
    assert_eq!(harness.commands(), [failed(2)]);

    paste(&mut harness, 3, 40_000);
    let peer = harness.peer;
    harness.net(NetInput::Down { peer, id: 1 });
    assert!(harness.commands().contains(&failed(3)));
    // With the peer gone, the next paste fails without asking.
    harness.event(
        Event::PasteWanted {
            paste: 4,
            format: PNG.into(),
        },
        41_000,
    );
    assert_eq!(harness.commands(), [failed(4)]);
}

#[test]
fn a_clipboard_manager_copying_mkcs_offer_is_not_offered_back() {
    let mut harness = Harness::new(true);
    harness.message(
        Message::ClipboardOffer {
            serial: 1,
            formats: formats(&[TEXT]),
        },
        0,
    );
    // The text is fetched ahead.
    harness.sent();
    harness.event(
        Event::ClipboardChanged {
            token: 2,
            formats: formats(&[TEXT]),
        },
        300,
    );
    assert_eq!(harness.sent(), []);
    // A real copy later is offered.
    harness.event(
        Event::ClipboardChanged {
            token: 3,
            formats: formats(&[TEXT]),
        },
        5000,
    );
    assert_eq!(harness.sent().len(), 1);
}

#[test]
fn with_sharing_off_nothing_is_offered_taken_or_read() {
    let mut harness = Harness::new(true);
    harness.event(
        Event::ClipboardChanged {
            token: 1,
            formats: formats(&[TEXT]),
        },
        0,
    );
    harness.sent();
    harness.commands();
    harness.engine.set_clipboard(ClipboardSettings {
        share: false,
        max_bytes: 1 << 20,
    });
    harness.message(
        Message::ClipboardFetch {
            request: 1,
            serial: 1,
            format: TEXT.into(),
            max: 1 << 20,
        },
        10,
    );
    assert!(matches!(
        harness.sent().as_slice(),
        [Message::ClipboardRefused { request: 1, .. }]
    ));
    harness.event(
        Event::ClipboardChanged {
            token: 2,
            formats: formats(&[TEXT]),
        },
        5000,
    );
    harness.message(
        Message::ClipboardOffer {
            serial: 4,
            formats: formats(&[TEXT]),
        },
        6000,
    );
    assert_eq!(harness.sent(), []);
    assert_eq!(harness.commands(), []);
}

#[test]
fn motion_travels_as_datagrams_to_a_peer_that_takes_them() {
    let mut harness = Harness::new(true);
    harness.cross_right(0);
    harness.event(
        Event::Input(InputEvent::PointerMotion { dx: 3.0, dy: 1.0 }),
        5,
    );
    harness.event(Event::Input(key(HidUsage::KEY_A, true)), 6);
    // This peer announced no `datagrams`: everything takes the control stream.
    assert!(harness.link.datagrams.borrow().is_empty());
    assert!(matches!(
        harness.sent().as_slice(),
        [
            Message::Enter(_),
            Message::Motion { .. },
            Message::Key { .. }
        ]
    ));

    let mut harness = Harness::new(true);
    harness
        .link
        .hello
        .capabilities
        .push(Capability::new("datagrams", 0));
    let (peer, link) = (harness.peer, harness.link.clone());
    harness.net(NetInput::Down { peer, id: 1 });
    harness.net(NetInput::Up { peer, link });
    harness.commands();
    harness.cross_right(0);
    harness.sent();
    harness.event(
        Event::Input(InputEvent::PointerMotion { dx: 3.0, dy: 1.0 }),
        5,
    );
    harness.event(Event::Input(key(HidUsage::KEY_A, true)), 6);
    assert!(matches!(
        harness.link.datagrams.borrow().as_slice(),
        [Message::Motion { epoch: 1, .. }]
    ));
    // Keys stay on the stream, reliable and in order.
    assert!(matches!(harness.sent().as_slice(), [Message::Key { .. }]));
}

#[test]
fn a_crossing_is_refused_while_sending() {
    let mut harness = Harness::new(true);
    harness.cross_right(0);
    harness.commands();
    harness.message(
        Message::Enter(Enter {
            epoch: 3,
            edge: Edge::Right,
            fraction: 0.5,
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        }),
        10,
    );
    assert_eq!(harness.commands(), []);
    assert_eq!(
        harness.engine.take_notes().last().map(String::as_str),
        Some("turned laptop's pointer back while sending this one's")
    );
}

#[test]
fn a_peer_moved_to_another_edge_gets_barriers_and_watching_there() {
    let mut harness = Harness::new(true);
    assert_eq!(harness.commands(), [Command::Watch(vec![Edge::Right])]);
    let peer = harness.peer;
    let now = harness.at(10);
    harness.engine.set_peers(
        vec![Peer {
            name: "laptop".into(),
            fingerprint: peer,
            edge: Edge::Top,
            since: 0,
            align: crate::config::Align::Stretch,
        }],
        now,
    );
    assert_eq!(
        harness.commands(),
        [
            Command::Edges(vec![Edge::Top]),
            Command::Watch(vec![Edge::Top])
        ]
    );
    // The link stays: moving a peer does not disconnect it.
    assert!(harness.engine.peer_states()[0].connected);
}

#[test]
fn a_peer_removed_mid_crossing_hands_the_pointer_back() {
    let mut harness = Harness::new(true);
    harness.cross_right(10);
    assert!(matches!(harness.engine.pointer(), Pointer::Away { .. }));
    harness.commands();
    let now = harness.at(20);
    harness.engine.set_peers(Vec::new(), now);
    let commands = harness.commands();
    assert!(
        commands.contains(&Command::Uncapture {
            edge: Edge::Right,
            fraction: 0.25
        }),
        "{commands:?}"
    );
    assert!(
        commands.contains(&Command::Edges(Vec::new())),
        "{commands:?}"
    );
    assert_eq!(harness.engine.pointer(), Pointer::Here);
    assert!(harness.engine.peer_states().is_empty());
}

fn their_enter(epoch: u32) -> Message {
    Message::Enter(Enter {
        epoch,
        edge: Edge::Right,
        fraction: 0.6,
        keys: Vec::new(),
        buttons: Vec::new(),
        locks: None,
    })
}

#[test]
fn crossing_into_each_other_at_once_lets_the_larger_key_go_first() {
    // The peer's key is the larger: this machine gives way and takes the peer's pointer.
    let mut harness = Harness::new(true);
    let smaller = Fingerprint::of_public_key(b"me");
    let me = if smaller < harness.peer {
        smaller
    } else {
        // Find a key smaller than the peer's.
        (0u8..=255)
            .map(|byte| Fingerprint::of_public_key(&[byte]))
            .find(|key| *key < harness.peer)
            .unwrap()
    };
    harness.engine.set_identity(me);
    harness.commands();
    harness.cross_right(0);
    harness.sent();
    harness.commands();
    // The same epoch both ways: once enough to keep both machines sending forever.
    harness.message(their_enter(1), 5);
    assert_eq!(harness.sent(), [Message::Leave { epoch: 1 }]);
    let commands = harness.commands();
    assert_eq!(
        commands[0],
        Command::Uncapture {
            edge: Edge::Right,
            fraction: 0.25
        }
    );
    assert!(matches!(commands[1], Command::Enter { .. }), "{commands:?}");
    assert!(matches!(harness.engine.pointer(), Pointer::Visiting { .. }));
    // Its heartbeats do not keep a crossing of this machine's alive: there is none.
    harness.message(Message::Heartbeat { epoch: 1 }, 100);
    assert!(matches!(harness.engine.pointer(), Pointer::Visiting { .. }));
}

#[test]
fn the_larger_key_turns_the_other_crossing_back() {
    let mut harness = Harness::new(true);
    let larger = (0u8..=255)
        .map(|byte| Fingerprint::of_public_key(&[byte]))
        .find(|key| *key > harness.peer)
        .unwrap();
    harness.engine.set_identity(larger);
    harness.commands();
    harness.cross_right(0);
    harness.sent();
    harness.commands();
    harness.message(their_enter(1), 5);
    assert_eq!(
        harness.sent(),
        [Message::Return {
            epoch: 1,
            fraction: 0.6
        }]
    );
    assert_eq!(harness.commands(), []);
    assert!(matches!(harness.engine.pointer(), Pointer::Away { .. }));
}

#[test]
fn a_machine_busy_with_another_pointer_turns_a_new_one_back() {
    let mut harness = Harness::new(false);
    let other = Fingerprint::of_public_key(b"desk");
    harness.engine.set_peers(
        vec![
            Peer {
                name: "laptop".into(),
                fingerprint: harness.peer,
                edge: Edge::Right,
                since: 0,
                align: crate::config::Align::Stretch,
            },
            Peer {
                name: "desk".into(),
                fingerprint: other,
                edge: Edge::Left,
                since: 0,
                align: crate::config::Align::Stretch,
            },
        ],
        harness.start,
    );
    let desk = FakeLink {
        id: 2,
        hello: hello(),
        sent: Rc::default(),
        datagrams: Rc::default(),
        transfers: Rc::default(),
    };
    harness.net(NetInput::Up {
        peer: other,
        link: desk.clone(),
    });
    harness.message(their_enter(4), 0);
    assert!(matches!(harness.engine.pointer(), Pointer::Visiting { .. }));
    let now = harness.at(10);
    harness.engine.on_net(
        NetInput::Message {
            peer: other,
            id: 2,
            message: their_enter(8),
        },
        now,
    );
    assert_eq!(
        *desk.sent.borrow(),
        [Message::Return {
            epoch: 8,
            fraction: 0.6
        }]
    );
    assert!(matches!(harness.engine.pointer(), Pointer::Visiting { ref peer } if peer == "laptop"));
}

/// Delivers `message` from the harness's peer over link `id`, at `millis`.
fn from_link(harness: &mut Harness, id: usize, message: Message, millis: u64) {
    let now = harness.at(millis);
    let peer = harness.peer;
    harness
        .engine
        .on_net(NetInput::Message { peer, id, message }, now);
}

/// A link from the harness's peer with the layout capability and aged clipboard offers.
fn modern_link(id: usize) -> FakeLink {
    let mut hello = hello();
    hello.capabilities = vec![
        Capability::new("input", 0),
        Capability::new("clipboard", 1),
        Capability::new("layout", 0),
    ];
    FakeLink {
        id,
        hello,
        sent: Rc::default(),
        datagrams: Rc::default(),
        transfers: Rc::default(),
    }
}

#[test]
fn the_newer_placement_of_two_machines_wins() {
    let mut harness = Harness::new(true);
    let peer = harness.peer;
    harness.engine.set_peers(
        vec![Peer {
            name: "laptop".into(),
            fingerprint: peer,
            edge: Edge::Right,
            since: 100,
            align: crate::config::Align::Stretch,
        }],
        harness.start,
    );
    // Connecting says where this machine's user put the peer.
    let link = modern_link(2);
    harness.net(NetInput::Up {
        peer,
        link: link.clone(),
    });
    assert_eq!(
        *link.sent.borrow(),
        [Message::Placement {
            edge: Edge::Right,
            since: 100
        }]
    );
    // An older placement by the peer's user changes nothing.
    from_link(
        &mut harness,
        2,
        Message::Placement {
            edge: Edge::Right,
            since: 50,
        },
        0,
    );
    assert_eq!(harness.engine.take_placements(), []);
    // A newer one, putting this machine beyond the peer's right edge, puts the peer on the left.
    from_link(
        &mut harness,
        2,
        Message::Placement {
            edge: Edge::Right,
            since: 200,
        },
        0,
    );
    assert_eq!(
        harness.engine.take_placements(),
        [super::Placed {
            peer,
            edge: Edge::Left,
            since: 200
        }]
    );
    // One that agrees with this machine's layout needs nothing.
    from_link(
        &mut harness,
        2,
        Message::Placement {
            edge: Edge::Left,
            since: 300,
        },
        0,
    );
    assert_eq!(harness.engine.take_placements(), []);
}

#[test]
fn a_peer_that_connects_gets_the_latest_copy_and_the_newer_copy_wins() {
    let text = "text/plain;charset=utf-8".to_owned();
    let mut harness = Harness::new(true);
    let peer = harness.peer;
    harness.net(NetInput::Down { peer, id: 1 });
    // Copied here while the peer was away.
    harness.event(
        Event::ClipboardChanged {
            token: 1,
            formats: vec![text.clone()],
        },
        1_000,
    );
    let link = modern_link(2);
    let now = harness.at(4_000);
    harness.engine.on_net(
        NetInput::Up {
            peer,
            link: link.clone(),
        },
        now,
    );
    assert!(
        link.sent.borrow().contains(&Message::ClipboardOfferAged {
            serial: 1,
            formats: vec![text.clone()],
            age_ms: 3_000,
        }),
        "{:?}",
        link.sent.borrow()
    );
    harness.commands();
    let offer = |harness: &mut Harness, age_ms: u64, millis: u64| {
        let message = Message::ClipboardOfferAged {
            serial: 7,
            formats: vec!["text/plain;charset=utf-8".to_owned()],
            age_ms,
        };
        from_link(harness, 2, message, millis);
    };
    // The peer's copy is older than this machine's: this one stays.
    offer(&mut harness, 3_500, 4_000);
    assert_eq!(harness.commands(), []);
    // A newer one replaces it.
    offer(&mut harness, 100, 4_100);
    assert_eq!(
        harness.commands(),
        [Command::OfferClipboard(vec![text.clone()])]
    );
    // The same offer again changes nothing.
    offer(&mut harness, 200, 4_200);
    assert_eq!(harness.commands(), []);
}

#[test]
fn copied_text_is_fetched_ahead_and_pastes_after_its_machine_left() {
    let mut harness = Harness::new(true);
    harness.message(
        Message::ClipboardOffer {
            serial: 5,
            formats: formats(&[TEXT, "text/html"]),
        },
        0,
    );
    let request = match harness.sent().as_slice() {
        [
            Message::ClipboardFetch {
                request,
                serial: 5,
                format,
                max,
            },
        ] if format == TEXT => {
            assert_eq!(*max, super::clipboard::PREFETCH_BYTES);
            *request
        }
        other => panic!("expected the text fetched ahead, got {other:?}"),
    };
    let peer = harness.peer;
    harness.net(NetInput::Transfer {
        peer,
        id: 1,
        transfer: Transfer::ClipboardData {
            request,
            data: b"hello".to_vec(),
        },
    });
    harness.commands();
    // Its machine goes away; the text still pastes, at once.
    harness.net(NetInput::Down { peer, id: 1 });
    harness.commands();
    harness.event(
        Event::PasteWanted {
            paste: 9,
            format: TEXT.into(),
        },
        100,
    );
    assert_eq!(
        harness.commands(),
        [Command::Paste {
            paste: 9,
            data: Some(b"hello".to_vec())
        }]
    );
    // Formatted text was not fetched ahead, and is gone with its machine.
    harness.event(
        Event::PasteWanted {
            paste: 10,
            format: "text/html".into(),
        },
        200,
    );
    assert_eq!(
        harness.commands(),
        [Command::Paste {
            paste: 10,
            data: None
        }]
    );
}

fn screen(width: u32, height: u32) -> Vec<mkc_proto::message::Monitor> {
    vec![mkc_proto::message::Monitor {
        x: 0,
        y: 0,
        width,
        height,
        scale: 1.0,
    }]
}

fn hit(harness: &mut Harness, fraction: f32, millis: u64) {
    harness.event(
        Event::EdgeHit {
            edge: Edge::Right,
            fraction,
            locks: None,
        },
        millis,
    );
}

#[test]
fn corners_kept_from_crossing_stay_reachable() {
    let mut harness = Harness::new(true);
    harness.engine.set_monitors(screen(1920, 1000));
    harness.engine.set_switching(super::Switching {
        corner: 50,
        delay: std::time::Duration::ZERO,
    });
    harness.commands();
    // 20 pixels from the top: a corner.
    hit(&mut harness, 0.02, 0);
    assert!(matches!(harness.commands()[..], [Command::Decline { .. }]));
    assert_eq!(harness.sent(), []);
    // The middle crosses.
    hit(&mut harness, 0.5, 10);
    assert!(matches!(harness.sent()[..], [Message::Enter(_)]));
}

#[test]
fn a_switching_delay_needs_a_push_that_lasts() {
    let mut harness = Harness::new(true);
    harness.engine.set_switching(super::Switching {
        corner: 0,
        delay: std::time::Duration::from_millis(300),
    });
    harness.commands();
    hit(&mut harness, 0.5, 0);
    hit(&mut harness, 0.5, 200);
    assert_eq!(
        harness.sent(),
        [],
        "pushing for less than the delay crosses nothing"
    );
    hit(&mut harness, 0.5, 350);
    assert!(matches!(harness.sent()[..], [Message::Enter(_)]));
}

#[test]
fn a_locked_pointer_stays_and_a_switch_goes_straight_there() {
    let mut harness = Harness::new(true);
    harness.commands();
    harness.engine.set_locked(true);
    hit(&mut harness, 0.5, 0);
    assert_eq!(harness.sent(), []);
    harness.engine.set_locked(false);
    let now = harness.at(500);
    assert!(harness.engine.switch_to("LAPTOP", now));
    assert!(matches!(
        harness.sent()[..],
        [Message::Enter(Enter { fraction, .. })] if (fraction - 0.5).abs() < 1e-6
    ));
    assert!(matches!(harness.engine.pointer(), Pointer::Away { .. }));
    // Not while the pointer is already away.
    let now = harness.at(600);
    assert!(!harness.engine.switch_to("laptop", now));
}

#[test]
fn screens_of_different_sizes_line_up_as_aligned() {
    let mut harness = Harness::new(true);
    let peer = harness.peer;
    harness.engine.set_monitors(screen(1920, 1200));
    harness.engine.set_peers(
        vec![Peer {
            name: "laptop".into(),
            fingerprint: peer,
            edge: Edge::Right,
            since: 0,
            align: crate::config::Align::Start,
        }],
        harness.start,
    );
    let mut hello = hello();
    hello.monitors = screen(1366, 600);
    let link = FakeLink {
        id: 2,
        hello,
        sent: Rc::default(),
        datagrams: Rc::default(),
        transfers: Rc::default(),
    };
    harness.net(NetInput::Up {
        peer,
        link: link.clone(),
    });
    harness.commands();
    // Lined up at the top: 300 pixels down here is 300 down there, half its height.
    hit(&mut harness, 0.25, 0);
    let sent = link.sent.borrow().clone();
    assert!(
        matches!(
            sent.last(),
            Some(Message::Enter(Enter { fraction, .. })) if (fraction - 0.5).abs() < 1e-4
        ),
        "{sent:?}"
    );
    // Coming back from the bottom of the laptop lands 600 pixels down here.
    let now = harness.at(100);
    harness.engine.on_net(
        NetInput::Message {
            peer,
            id: 2,
            message: Message::Return {
                epoch: 1,
                fraction: 1.0,
            },
        },
        now,
    );
    assert!(harness.commands().iter().any(|command| matches!(
        command,
        Command::Uncapture { fraction, .. } if (fraction - 0.5).abs() < 1e-4
    )));
}

#[test]
fn a_locked_screen_is_told_to_peers_that_listen() {
    let mut harness = Harness::new(true);
    let peer = harness.peer;
    let mut hello = hello();
    hello.capabilities.push(Capability::new("lock", 0));
    let link = FakeLink {
        id: 2,
        hello,
        sent: Rc::default(),
        datagrams: Rc::default(),
        transfers: Rc::default(),
    };
    harness.net(NetInput::Up {
        peer,
        link: link.clone(),
    });
    harness.engine.screen_locked();
    assert!(link.sent.borrow().contains(&Message::ScreenLocked));
    assert!(!harness.engine.take_lock_asked());
    from_link(&mut harness, 2, Message::ScreenLocked, 0);
    assert!(harness.engine.take_lock_asked());
    assert!(!harness.engine.take_lock_asked(), "asked once");
}

#[test]
fn hotkeys_cycle_the_pointer_and_stay_here() {
    use super::Hotkey;
    let mut harness = Harness::new(true);
    let laptop = harness.peer;
    let desk = Fingerprint::of_public_key(b"desk");
    harness.engine.set_peers(
        vec![
            Peer {
                name: "laptop".into(),
                fingerprint: laptop,
                edge: Edge::Right,
                since: 0,
                align: crate::config::Align::Stretch,
            },
            Peer {
                name: "desk".into(),
                fingerprint: desk,
                edge: Edge::Left,
                since: 0,
                align: crate::config::Align::Stretch,
            },
        ],
        harness.start,
    );
    let desk_link = FakeLink {
        id: 2,
        hello: hello(),
        sent: Rc::default(),
        datagrams: Rc::default(),
        transfers: Rc::default(),
    };
    harness.net(NetInput::Up {
        peer: desk,
        link: desk_link.clone(),
    });
    let f12 = HidUsage::from_code("F12").unwrap();
    harness.engine.set_hotkeys(vec![
        (Hotkey::Next, vec![HidUsage::CONTROL_LEFT, f12]),
        (Hotkey::Lock, Vec::new()),
    ]);
    // Only hotkeys with keys go to the desktop.
    assert!(harness.commands().iter().any(|command| matches!(
        command,
        Command::Hotkeys(specs) if specs.len() == 1 && specs[0].keys.len() == 2
    )));

    // Pressed here, by the desktop's report: to the first machine by edge, the left one.
    harness.event(Event::Hotkey(0), 0);
    assert!(matches!(
        desk_link.sent.borrow().last(),
        Some(Message::Enter(_))
    ));
    assert!(matches!(harness.engine.pointer(), Pointer::Away { ref peer } if peer == "desk"));

    // Pressed while away, in the captured keys: on to the next one, and no key reaches desk.
    desk_link.sent.borrow_mut().clear();
    harness.event(Event::Input(key(HidUsage::CONTROL_LEFT, true)), 10);
    harness.event(Event::Input(key(f12, true)), 20);
    let to_desk = desk_link.sent.borrow().clone();
    assert!(
        to_desk.contains(&Message::Leave { epoch: 1 }),
        "{to_desk:?}"
    );
    assert!(
        !to_desk
            .iter()
            .any(|message| matches!(message, Message::Key { key, .. } if *key == f12)),
        "{to_desk:?}"
    );
    assert!(matches!(harness.engine.pointer(), Pointer::Away { ref peer } if peer == "laptop"));
    assert!(matches!(harness.sent().last(), Some(Message::Enter(_))));
    // The hotkey's release goes nowhere either.
    harness.event(Event::Input(key(f12, false)), 30);
    assert!(
        !harness
            .sent()
            .iter()
            .any(|message| matches!(message, Message::Key { key, .. } if *key == f12))
    );
    // Once more: past the last machine, back here.
    harness.event(Event::Input(key(f12, true)), 40);
    assert_eq!(harness.engine.pointer(), Pointer::Here);
}

#[test]
fn a_controlled_pointer_is_passed_on_through_the_middle_machine() {
    // This machine sits between desk, on its left, and laptop, on its right.
    let mut harness = Harness::new(false);
    let laptop = harness.peer;
    let desk = Fingerprint::of_public_key(b"desk");
    harness.engine.set_peers(
        vec![
            Peer {
                name: "laptop".into(),
                fingerprint: laptop,
                edge: Edge::Right,
                since: 0,
                align: crate::config::Align::Stretch,
            },
            Peer {
                name: "desk".into(),
                fingerprint: desk,
                edge: Edge::Left,
                since: 0,
                align: crate::config::Align::Stretch,
            },
        ],
        harness.start,
    );
    let desk_link = FakeLink {
        id: 2,
        hello: hello(),
        sent: Rc::default(),
        datagrams: Rc::default(),
        transfers: Rc::default(),
    };
    harness.net(NetInput::Up {
        peer: desk,
        link: desk_link.clone(),
    });
    let from_desk = |harness: &mut Harness, message: Message, millis: u64| {
        let now = harness.at(millis);
        harness.engine.on_net(
            NetInput::Message {
                peer: desk,
                id: 2,
                message,
            },
            now,
        );
    };
    from_desk(
        &mut harness,
        Message::Enter(Enter {
            epoch: 7,
            edge: Edge::Left,
            fraction: 0.5,
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        }),
        0,
    );
    harness.commands();
    // Desk's pointer leaves by the right edge, where laptop is: it goes on there.
    harness.event(
        Event::PointerExit {
            edge: Edge::Right,
            fraction: 0.3,
        },
        500,
    );
    let relayed = match harness.sent().as_slice() {
        [Message::Enter(enter)] => {
            assert_eq!(enter.edge, Edge::Left);
            assert!((enter.fraction - 0.3).abs() < 1e-6);
            enter.epoch
        }
        other => panic!("expected the pointer passed on, got {other:?}"),
    };
    assert!(harness.commands().contains(&Command::Leave));
    assert!(matches!(harness.engine.pointer(), Pointer::Visiting { ref peer } if peer == "desk"));
    // Desk's input goes on to laptop, in the relayed crossing.
    from_desk(
        &mut harness,
        Message::Key {
            epoch: 7,
            key: HidUsage::KEY_A,
            pressed: true,
        },
        510,
    );
    assert_eq!(
        harness.sent(),
        [Message::Key {
            epoch: relayed,
            key: HidUsage::KEY_A,
            pressed: true
        }]
    );
    assert_eq!(harness.commands(), [], "nothing is injected here");
    // Back from laptop: the pointer is here again, still desk's.
    harness.message(
        Message::Return {
            epoch: relayed,
            fraction: 0.6,
        },
        600,
    );
    assert!(harness.commands().iter().any(|command| matches!(
        command,
        Command::Enter { edge: Edge::Right, fraction, .. } if (fraction - 0.6).abs() < 1e-6
    )));
    // Laptop hears that the crossing it received is over.
    assert_eq!(harness.sent(), [Message::Leave { epoch: relayed }]);
    from_desk(
        &mut harness,
        Message::Key {
            epoch: 7,
            key: HidUsage::KEY_A,
            pressed: false,
        },
        610,
    );
    assert!(
        harness
            .commands()
            .iter()
            .any(|command| matches!(command, Command::Inject(_)))
    );
    // Desk leaving ends it all.
    harness.event(
        Event::PointerExit {
            edge: Edge::Right,
            fraction: 0.5,
        },
        1200,
    );
    let relayed = match harness.sent().as_slice() {
        [Message::Enter(enter)] => enter.epoch,
        other => panic!("{other:?}"),
    };
    from_desk(&mut harness, Message::Leave { epoch: 7 }, 1300);
    assert_eq!(harness.sent(), [Message::Leave { epoch: relayed }]);
    assert_eq!(harness.engine.pointer(), Pointer::Here);
}

#[test]
fn pasting_the_same_copy_again_fetches_it_once() {
    let mut harness = Harness::new(true);
    let files = mkc_proto::bundle::FORMAT.to_owned();
    harness.message(
        Message::ClipboardOffer {
            serial: 4,
            formats: vec![files.clone()],
        },
        0,
    );
    harness.commands();
    // A file manager asks twice before the first answer arrives: one fetch serves both.
    harness.event(
        Event::PasteWanted {
            paste: 1,
            format: files.clone(),
        },
        10,
    );
    harness.event(
        Event::PasteWanted {
            paste: 2,
            format: files.clone(),
        },
        20,
    );
    let fetches: Vec<u32> = harness
        .sent()
        .iter()
        .filter_map(|message| match message {
            Message::ClipboardFetch { request, .. } => Some(*request),
            _ => None,
        })
        .collect();
    assert_eq!(fetches.len(), 1, "{fetches:?}");
    let now = harness.at(30);
    harness
        .engine
        .fetch_answered(harness.peer, fetches[0], Ok(b"bundle".to_vec()), now);
    let pasted: Vec<u64> = harness
        .commands()
        .iter()
        .filter_map(|command| match command {
            Command::Paste {
                paste,
                data: Some(data),
            } if data == b"bundle" => Some(*paste),
            _ => None,
        })
        .collect();
    assert_eq!(pasted, [1, 2]);
    // Asked again later: answered from what came, with nothing fetched.
    harness.event(
        Event::PasteWanted {
            paste: 3,
            format: files,
        },
        40,
    );
    assert!(harness.sent().is_empty());
    assert!(harness.commands().contains(&Command::Paste {
        paste: 3,
        data: Some(b"bundle".to_vec()),
    }));
}

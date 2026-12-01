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
            formats: formats(&[TEXT]),
        },
        0,
    );
    harness.commands();
    let paste = |harness: &mut Harness, paste: u64, millis: u64| -> u32 {
        harness.event(
            Event::PasteWanted {
                paste,
                format: TEXT.into(),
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
    harness.tick(2000 + 9_000);
    assert_eq!(harness.commands(), []);
    harness.tick(2000 + 10_100);
    assert_eq!(harness.commands(), [failed(2)]);

    paste(&mut harness, 3, 20_000);
    let peer = harness.peer;
    harness.net(NetInput::Down { peer, id: 1 });
    assert!(harness.commands().contains(&failed(3)));
    // With the peer gone, the next paste fails without asking.
    harness.event(
        Event::PasteWanted {
            paste: 4,
            format: TEXT.into(),
        },
        21_000,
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
        Some("ignored laptop's pointer while sending this one's")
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

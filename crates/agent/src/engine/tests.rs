use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use mkc_core::input::InputEvent;
use mkc_core::layout::Edge;
use mkc_net::Fingerprint;
use mkc_proto::message::{Capability, Enter, Hello};
use mkc_proto::{HidUsage, Message, Transfer};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::{Engine, NetInput, Peer, PeerLink, Pointer};
use crate::platform::{Command, Event};

#[derive(Clone)]
struct FakeLink {
    id: usize,
    hello: Hello,
    sent: Rc<RefCell<Vec<Message>>>,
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
        capabilities: vec![
            Capability::new("input", 0),
            Capability::new("clipboard-text", 0),
        ],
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

#[test]
fn clipboard_text_is_shared_once_per_copy_and_never_echoed() {
    let mut harness = Harness::new(true);
    harness.event(Event::Clipboard("first".into()), 0);
    // Windows can report one copy several times.
    harness.event(Event::Clipboard("first".into()), 5);
    harness.event(Event::Clipboard("first".into()), 9);
    assert_eq!(
        *harness.link.transfers.borrow(),
        [Transfer::ClipboardText {
            text: "first".into()
        }]
    );
    // Copying the same text again later sends it again.
    harness.event(Event::Clipboard("first".into()), 3000);
    assert_eq!(harness.link.transfers.borrow().len(), 2);

    // Text from the peer lands on the clipboard; its change notice is not sent back.
    let peer = harness.peer;
    harness.engine.on_net(
        NetInput::Transfer {
            peer,
            id: 1,
            transfer: Transfer::ClipboardText {
                text: "second".into(),
            },
        },
        harness.at(4000),
    );
    assert!(
        harness
            .commands()
            .contains(&Command::WriteClipboard("second".into()))
    );
    harness.event(Event::Clipboard("second".into()), 4010);
    assert_eq!(harness.link.transfers.borrow().len(), 2);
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

//! Three engines in a row over real QUIC on localhost, desk, middle and laptop, with the desktops
//! replaced by channels: desk's pointer goes through middle to laptop, types there, and comes
//! back.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use mkc_agent::engine::{Engine, Peer, Pointer};
use mkc_agent::net_input;
use mkc_agent::platform::{Command, Event};
use mkc_core::input::InputEvent;
use mkc_core::layout::Edge;
use mkc_net::{Fingerprint, Identity, Link, NetEvent, Network, Trust};
use mkc_proto::HidUsage;
use mkc_proto::message::{Capability, Hello};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

struct Agent {
    engine: Engine<Link>,
    network: Network,
    events: UnboundedReceiver<NetEvent>,
    commands: UnboundedReceiver<Command>,
    seen: Vec<Command>,
}

impl Agent {
    fn start(name: &str, me: &Identity, peers: &[(&str, Fingerprint, Edge)]) -> Self {
        let hello = Hello {
            protocol: 0,
            name: name.into(),
            os: "test".into(),
            version: "0.1.0".into(),
            capabilities: vec![Capability::new("input", 0)],
            monitors: Vec::new(),
        };
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let trust = Trust::new(peers.iter().map(|peer| peer.1));
        let (network, events) = Network::start(local, me, trust, hello).unwrap();
        let (commands_tx, commands) = unbounded_channel();
        let engine = Engine::new(
            peers
                .iter()
                .map(|(name, fingerprint, edge)| Peer {
                    name: (*name).into(),
                    fingerprint: *fingerprint,
                    edge: *edge,
                    since: 0,
                    align: mkc_agent::config::Align::Stretch,
                })
                .collect(),
            true,
            vec![HidUsage::CONTROL_LEFT, HidUsage::ESCAPE],
            commands_tx,
        );
        Self {
            engine,
            network,
            events,
            commands,
            seen: Vec::new(),
        }
    }

    fn step(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            if let Some(input) = net_input(event) {
                self.engine.on_net(input, Instant::now());
            }
        }
        self.engine.on_tick(Instant::now());
        while let Ok(command) = self.commands.try_recv() {
            self.seen.push(command);
        }
    }
}

/// Runs the agents until `done` holds.
async fn pump(agents: &mut [&mut Agent], done: impl Fn(&[&mut Agent]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(agents) {
        if Instant::now() >= deadline {
            let state: Vec<_> = agents
                .iter_mut()
                .map(|agent| (agent.engine.pointer(), agent.engine.take_notes()))
                .collect();
            panic!("timed out: {state:#?}");
        }
        for agent in agents.iter_mut() {
            agent.step();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pointer_goes_through_the_middle_machine_and_back() {
    let (desk_id, middle_id, laptop_id) = (
        Identity::generate().unwrap(),
        Identity::generate().unwrap(),
        Identity::generate().unwrap(),
    );
    let (d, m, l) = (
        desk_id.fingerprint(),
        middle_id.fingerprint(),
        laptop_id.fingerprint(),
    );
    let mut desk = Agent::start("desk", &desk_id, &[("middle", m, Edge::Right)]);
    let mut middle = Agent::start(
        "middle",
        &middle_id,
        &[("desk", d, Edge::Left), ("laptop", l, Edge::Right)],
    );
    let mut laptop = Agent::start("laptop", &laptop_id, &[("middle", m, Edge::Left)]);
    let middle_address = middle.network.local_addr().unwrap().to_string();
    desk.network.keep_dialing(m, Some(middle_address.clone()));
    laptop.network.keep_dialing(m, Some(middle_address));
    let connected = |agents: &[&mut Agent]| {
        agents[0]
            .engine
            .peer_states()
            .iter()
            .all(|peer| peer.connected)
            && agents[1]
                .engine
                .peer_states()
                .iter()
                .all(|peer| peer.connected)
            && agents[2]
                .engine
                .peer_states()
                .iter()
                .all(|peer| peer.connected)
    };
    pump(&mut [&mut desk, &mut middle, &mut laptop], connected).await;

    // Desk's pointer crosses onto middle.
    desk.engine.on_platform(
        Event::EdgeHit {
            edge: Edge::Right,
            fraction: 0.5,
            locks: None,
        },
        Instant::now(),
    );
    pump(&mut [&mut desk, &mut middle, &mut laptop], |agents| {
        matches!(agents[1].engine.pointer(), Pointer::Visiting { .. })
    })
    .await;
    // On middle, it leaves by the right edge, toward laptop.
    tokio::time::sleep(Duration::from_millis(200)).await;
    middle.engine.on_platform(
        Event::PointerExit {
            edge: Edge::Right,
            fraction: 0.4,
        },
        Instant::now(),
    );
    pump(&mut [&mut desk, &mut middle, &mut laptop], |agents| {
        matches!(agents[2].engine.pointer(), Pointer::Visiting { ref peer } if peer == "middle")
    })
    .await;
    // Desk types: the key is pressed on laptop, not on middle.
    desk.engine.on_platform(
        Event::Input(InputEvent::Key {
            key: HidUsage::KEY_A,
            pressed: true,
        }),
        Instant::now(),
    );
    let typed = Command::Inject(InputEvent::Key {
        key: HidUsage::KEY_A,
        pressed: true,
    });
    pump(&mut [&mut desk, &mut middle, &mut laptop], |agents| {
        agents[2].seen.contains(&typed)
    })
    .await;
    assert!(!middle.seen.contains(&typed), "middle injected desk's key");
    // Laptop's pointer goes back across its left edge: it lands on middle again.
    tokio::time::sleep(Duration::from_millis(200)).await;
    laptop.engine.on_platform(
        Event::PointerExit {
            edge: Edge::Left,
            fraction: 0.6,
        },
        Instant::now(),
    );
    pump(&mut [&mut desk, &mut middle, &mut laptop], |agents| {
        agents[2].engine.pointer() == Pointer::Here
            && agents[1].seen.iter().any(|command| {
                matches!(
                    command,
                    Command::Enter {
                        edge: Edge::Right,
                        ..
                    }
                )
            })
    })
    .await;
    assert!(matches!(middle.engine.pointer(), Pointer::Visiting { ref peer } if peer == "desk"));
    assert!(matches!(desk.engine.pointer(), Pointer::Away { .. }));
}

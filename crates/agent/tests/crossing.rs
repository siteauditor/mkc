//! Two engines over real QUIC on localhost, with the desktops replaced by channels: the whole
//! crossing protocol end to end, including a sender that falls silent mid-keypress.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use mkc_agent::engine::{CROSS_GUARD, Engine, Peer, RETURN_GUARD};
use mkc_agent::net_input;
use mkc_agent::platform::{Command, Event};
use mkc_core::input::InputEvent;
use mkc_core::layout::Edge;
use mkc_net::{Identity, Link, NetEvent, Network, Trust};
use mkc_proto::HidUsage;
use mkc_proto::message::{Capability, Hello};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

struct Agent {
    engine: Engine<Link>,
    _network: Network,
    events: UnboundedReceiver<NetEvent>,
    commands: UnboundedReceiver<Command>,
    /// Every command the engine gave its desktop.
    seen: Vec<Command>,
}

impl Agent {
    fn start(name: &str, me: &Identity, peer: (&str, &Identity, Edge)) -> Self {
        let hello = Hello {
            protocol: 0,
            name: name.into(),
            os: "test".into(),
            version: "0.1.0".into(),
            capabilities: vec![Capability::new("input", 0), Capability::new("clipboard", 0)],
            monitors: Vec::new(),
        };
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let trust = Trust::new([peer.1.fingerprint()]);
        let (network, events) = Network::start(local, me, trust, hello).unwrap();
        let (commands_tx, commands) = unbounded_channel();
        let engine = Engine::new(
            vec![Peer {
                name: peer.0.into(),
                fingerprint: peer.1.fingerprint(),
                edge: peer.2,
                since: 0,
                align: mkc_agent::config::Align::Stretch,
            }],
            true,
            vec![HidUsage::CONTROL_LEFT, HidUsage::ESCAPE],
            commands_tx,
        );
        Self {
            engine,
            _network: network,
            events,
            commands,
            seen: Vec::new(),
        }
    }

    fn collect(&mut self) {
        while let Ok(command) = self.commands.try_recv() {
            self.seen.push(command);
        }
    }

    fn handle(&mut self, event: NetEvent) {
        if let Some(input) = net_input(event) {
            self.engine.on_net(input, Instant::now());
        }
    }

    fn saw(&self, command: &Command) -> bool {
        self.seen.contains(command)
    }
}

/// Runs both agents, or only `b` when `a_alive` is false, until `done` holds.
async fn pump(a: &mut Agent, b: &mut Agent, a_alive: bool, done: impl Fn(&Agent, &Agent) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    loop {
        a.collect();
        b.collect();
        if done(a, b) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out; a saw {:?}, b saw {:?}",
            a.seen,
            b.seen
        );
        tokio::select! {
            Some(event) = a.events.recv(), if a_alive => a.handle(event),
            Some(event) = b.events.recv() => b.handle(event),
            _ = tick.tick() => {
                let now = Instant::now();
                if a_alive {
                    a.engine.on_tick(now);
                }
                b.engine.on_tick(now);
            }
        }
    }
}

/// Runs both agents for `duration`.
async fn run_for(a: &mut Agent, b: &mut Agent, duration: Duration) {
    let until = Instant::now() + duration;
    pump(a, b, true, move |_, _| Instant::now() >= until).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_machines_share_a_pointer_keyboard_and_clipboard() {
    let (desk_key, laptop_key) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    // The laptop sits right of the desk.
    let mut desk = Agent::start("desk", &desk_key, ("laptop", &laptop_key, Edge::Right));
    let mut laptop = Agent::start("laptop", &laptop_key, ("desk", &desk_key, Edge::Left));
    let laptop_address = laptop._network.local_addr().unwrap().to_string();
    desk._network
        .keep_dialing(laptop_key.fingerprint(), Some(laptop_address));

    pump(&mut desk, &mut laptop, true, |a, b| {
        a.saw(&Command::Watch(vec![Edge::Right])) && b.saw(&Command::Watch(vec![Edge::Left]))
    })
    .await;

    // The desk's pointer crosses its right edge, a third of the way down.
    desk.engine.on_platform(
        Event::EdgeHit {
            edge: Edge::Right,
            fraction: 0.33,
            locks: None,
        },
        Instant::now(),
    );
    pump(&mut desk, &mut laptop, true, |_, b| {
        b.seen.iter().any(|command| {
            matches!(command, Command::Enter { edge: Edge::Left, fraction, .. } if *fraction == 0.33)
        })
    })
    .await;
    assert!(desk.saw(&Command::Capture { edge: Edge::Right }));

    // Typing on the desk lands on the laptop.
    let press = InputEvent::Key {
        key: HidUsage::KEY_A,
        pressed: true,
    };
    desk.engine.on_platform(Event::Input(press), Instant::now());
    pump(&mut desk, &mut laptop, true, |_, b| {
        b.saw(&Command::Inject(press))
    })
    .await;

    // Moving back across the laptop's left edge, once the pointer has settled, returns it to the
    // desk.
    run_for(
        &mut desk,
        &mut laptop,
        RETURN_GUARD + Duration::from_millis(50),
    )
    .await;
    laptop.engine.on_platform(
        Event::PointerExit {
            edge: Edge::Left,
            fraction: 0.5,
        },
        Instant::now(),
    );
    pump(&mut desk, &mut laptop, true, |a, b| {
        a.saw(&Command::Uncapture {
            edge: Edge::Right,
            fraction: 0.5,
        }) && b.saw(&Command::ReleaseAll)
    })
    .await;

    // An image copied on the desk is offered to the laptop, and moves only when pasted there.
    let png = "image/png".to_owned();
    desk.engine.on_platform(
        Event::ClipboardChanged {
            token: 1,
            formats: vec![png.clone()],
        },
        Instant::now(),
    );
    pump(&mut desk, &mut laptop, true, |_, b| {
        b.saw(&Command::OfferClipboard(vec!["image/png".into()]))
    })
    .await;
    laptop.engine.on_platform(
        Event::PasteWanted {
            paste: 1,
            format: png.clone(),
        },
        Instant::now(),
    );
    let read = Command::ReadClipboard {
        read: 1,
        token: 1,
        format: png.clone(),
        limit: 32 << 20,
    };
    pump(&mut desk, &mut laptop, true, |a, _| a.saw(&read)).await;
    // Five megabytes, as a large screenshot might be.
    let image: Vec<u8> = (0..5u32 << 20).map(|byte| (byte % 251) as u8).collect();
    desk.engine.on_platform(
        Event::ClipboardRead {
            read: 1,
            data: Ok(image.clone()),
        },
        Instant::now(),
    );
    let pasted = Command::Paste {
        paste: 1,
        data: Some(image),
    };
    pump(&mut desk, &mut laptop, true, |_, b| b.saw(&pasted)).await;

    // Cross again and hold Shift, then the desk falls silent, as if its cable were pulled: the
    // laptop releases Shift within about a second.
    run_for(
        &mut desk,
        &mut laptop,
        CROSS_GUARD + Duration::from_millis(50),
    )
    .await;
    desk.engine.on_platform(
        Event::EdgeHit {
            edge: Edge::Right,
            fraction: 0.5,
            locks: None,
        },
        Instant::now(),
    );
    let shift = InputEvent::Key {
        key: HidUsage::SHIFT_LEFT,
        pressed: true,
    };
    desk.engine.on_platform(Event::Input(shift), Instant::now());
    laptop.seen.clear();
    pump(&mut desk, &mut laptop, true, |_, b| {
        b.saw(&Command::Inject(shift))
    })
    .await;
    let silent_since = Instant::now();
    pump(&mut desk, &mut laptop, false, |_, b| {
        b.saw(&Command::ReleaseAll)
    })
    .await;
    let waited = silent_since.elapsed();
    assert!(
        waited < Duration::from_millis(1500),
        "the laptop released the stuck key after {waited:?}"
    );
}

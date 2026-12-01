//! The latency harness: two engines over real QUIC on localhost, through a relay that drops,
//! delays and reorders packets as a busy Wi-Fi network might. It times each pointer motion from
//! the sending engine to the receiving engine's injection, with motion on the control stream and
//! as datagrams.
//!
//! `cargo test --release -p mkc-agent --test latency -- --ignored --nocapture` prints a table
//! over several networks. The plain tests check what must hold on any network: every motion and
//! keystroke arrives on a clean one, and keystrokes arrive in order on a lossy one.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use mkc_agent::engine::{Engine, Peer};
use mkc_agent::net_input;
use mkc_agent::platform::{Command, Event};
use mkc_core::input::InputEvent;
use mkc_core::layout::Edge;
use mkc_net::{Identity, Link, NetEvent, Network, Trust};
use mkc_proto::HidUsage;
use mkc_proto::message::{Capability, Hello};
use tokio::net::UdpSocket;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

/// A network, as the relay plays it: what it does to each packet, both ways.
#[derive(Debug, Clone, Copy)]
struct Conditions {
    name: &'static str,
    /// The share of packets dropped.
    loss: f64,
    /// Each packet's one-way delay: `delay`, plus up to `jitter` more, which reorders packets.
    delay: Duration,
    jitter: Duration,
}

const CLEAN: Conditions = Conditions {
    name: "clean",
    loss: 0.0,
    delay: Duration::ZERO,
    jitter: Duration::ZERO,
};

/// Networks for the report, from a quiet wired one to a poor Wi-Fi.
const NETWORKS: [Conditions; 5] = [
    CLEAN,
    Conditions {
        name: "LAN, 1 ms",
        loss: 0.0,
        delay: Duration::from_millis(1),
        jitter: Duration::ZERO,
    },
    Conditions {
        name: "Wi-Fi, 1% loss",
        loss: 0.01,
        delay: Duration::from_millis(2),
        jitter: Duration::from_millis(2),
    },
    Conditions {
        name: "Wi-Fi, 5% loss",
        loss: 0.05,
        delay: Duration::from_millis(2),
        jitter: Duration::from_millis(3),
    },
    Conditions {
        name: "poor, 10% loss",
        loss: 0.10,
        delay: Duration::from_millis(10),
        jitter: Duration::from_millis(10),
    },
];

/// xorshift64*, seeded, so a run repeats.
struct Random(u64);

impl Random {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let value = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11;
        #[expect(clippy::cast_precision_loss, reason = "53 bits make an exact f64")]
        let unit = value as f64 / (1u64 << 53) as f64;
        unit
    }
}

/// Starts a relay to `target`, and returns the address to send to instead.
async fn relay(target: SocketAddr, conditions: Conditions, seed: u64) -> SocketAddr {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let address = front.local_addr().unwrap();
    let client: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    let random = Arc::new(Mutex::new(Random(seed)));
    let forward = move |socket: Arc<UdpSocket>, to: SocketAddr, data: Vec<u8>| {
        let (dropped, delay) = {
            let mut random = random.lock().unwrap_or_else(PoisonError::into_inner);
            let dropped = random.unit() < conditions.loss;
            (
                dropped,
                conditions.delay + conditions.jitter.mul_f64(random.unit()),
            )
        };
        if dropped {
            return;
        }
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let _ = socket.send_to(&data, to).await;
        });
    };
    let (inbound, outbound) = (forward.clone(), forward);
    let (from_front, to_back, seen) = (Arc::clone(&front), Arc::clone(&back), Arc::clone(&client));
    tokio::spawn(async move {
        let mut buffer = vec![0; 65_536];
        while let Ok((len, from)) = from_front.recv_from(&mut buffer).await {
            *seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(from);
            inbound(Arc::clone(&to_back), target, buffer[..len].to_vec());
        }
    });
    tokio::spawn(async move {
        let mut buffer = vec![0; 65_536];
        while let Ok((len, _)) = back.recv_from(&mut buffer).await {
            let to = *client.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(to) = to {
                outbound(Arc::clone(&front), to, buffer[..len].to_vec());
            }
        }
    });
    address
}

struct Agent {
    engine: Engine<Link>,
    network: Network,
    events: UnboundedReceiver<NetEvent>,
    commands: UnboundedReceiver<Command>,
}

impl Agent {
    fn start(name: &str, me: &Identity, peer: (&str, &Identity, Edge), datagrams: bool) -> Self {
        let mut capabilities = vec![Capability::new("input", 0)];
        if datagrams {
            capabilities.push(Capability::new("datagrams", 0));
        }
        let hello = Hello {
            protocol: 0,
            name: name.into(),
            os: "test".into(),
            version: "0.1.0".into(),
            capabilities,
            monitors: Vec::new(),
        };
        let trust = Trust::new([peer.1.fingerprint()]);
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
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
            network,
            events,
            commands,
        }
    }

    fn handle(&mut self, event: NetEvent) {
        if let Some(input) = net_input(event) {
            self.engine.on_net(input, Instant::now());
        }
    }
}

/// Two agents, the desk sending to the laptop through a relay, with the pointer crossed over.
async fn crossed(conditions: Conditions, datagrams: bool) -> (Agent, Agent) {
    let (desk_key, laptop_key) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let mut desk = Agent::start(
        "desk",
        &desk_key,
        ("laptop", &laptop_key, Edge::Right),
        datagrams,
    );
    let mut laptop = Agent::start(
        "laptop",
        &laptop_key,
        ("desk", &desk_key, Edge::Left),
        datagrams,
    );
    let through = relay(
        laptop.network.local_addr().unwrap(),
        conditions,
        0x6D6B_6321,
    )
    .await;
    desk.network
        .keep_dialing(laptop_key.fingerprint(), Some(through.to_string()));
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut crossed = false;
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    loop {
        assert!(
            Instant::now() < deadline,
            "the pointer did not cross on {}",
            conditions.name
        );
        tokio::select! {
            Some(event) = desk.events.recv() => desk.handle(event),
            Some(event) = laptop.events.recv() => laptop.handle(event),
            _ = tick.tick() => {
                let now = Instant::now();
                desk.engine.on_tick(now);
                laptop.engine.on_tick(now);
            }
        }
        while let Ok(command) = desk.commands.try_recv() {
            if command == Command::Watch(vec![Edge::Right]) && !crossed {
                desk.engine.on_platform(
                    Event::EdgeHit {
                        edge: Edge::Right,
                        fraction: 0.5,
                        locks: None,
                    },
                    Instant::now(),
                );
            }
        }
        while let Ok(command) = laptop.commands.try_recv() {
            if matches!(command, Command::Enter { .. }) {
                crossed = true;
            }
        }
        if crossed {
            return (desk, laptop);
        }
    }
}

/// What one run measured.
#[derive(Debug)]
struct Report {
    sent: usize,
    /// Each delivered motion's latency, sorted.
    latencies: Vec<Duration>,
    /// The keys injected, in order.
    keys: Vec<HidUsage>,
}

impl Report {
    fn percentile(&self, share: f64) -> Duration {
        let Some(last) = self.latencies.len().checked_sub(1) else {
            return Duration::ZERO;
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "an index into a short list"
        )]
        let index = (last as f64 * share).round() as usize;
        self.latencies[index.min(last)]
    }
}

/// Sends `count` motions, one a millisecond, with a keystroke every tenth, and times them.
/// `datagrams` has both agents announce them, so motion travels as datagrams.
async fn measure(conditions: Conditions, count: u32, datagrams: bool) -> Report {
    let (mut desk, mut laptop) = crossed(conditions, datagrams).await;
    let mut sent_at = Vec::new();
    let mut arrived: HashMap<u32, Instant> = HashMap::new();
    let mut keys = Vec::new();
    let mut pace = tokio::time::interval(Duration::from_millis(1));
    let mut sent = 0u32;
    let mut done_sending: Option<Instant> = None;
    let mut ticks = 0u32;
    loop {
        tokio::select! {
            Some(event) = desk.events.recv() => desk.handle(event),
            Some(event) = laptop.events.recv() => laptop.handle(event),
            _ = pace.tick() => {
                let now = Instant::now();
                ticks += 1;
                if ticks.is_multiple_of(20) {
                    desk.engine.on_tick(now);
                    laptop.engine.on_tick(now);
                }
                if sent < count {
                    // The motion's number travels as its distance, which arrives unchanged.
                    let motion = InputEvent::PointerMotion { dx: f64::from(sent + 1), dy: 0.0 };
                    desk.engine.on_platform(Event::Input(motion), now);
                    if sent.is_multiple_of(10) {
                        let key = InputEvent::Key { key: key_for(sent / 10), pressed: true };
                        desk.engine.on_platform(Event::Input(key), now);
                    }
                    sent_at.push(now);
                    sent += 1;
                    if sent == count {
                        done_sending = Some(now);
                    }
                }
            }
        }
        let now = Instant::now();
        while let Ok(command) = laptop.commands.try_recv() {
            match command {
                Command::Inject(InputEvent::PointerMotion { dx, .. }) => {
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "a motion's number"
                    )]
                    let number = dx as u32;
                    arrived.entry(number - 1).or_insert(now);
                }
                Command::Inject(InputEvent::Key { key, pressed: true }) => keys.push(key),
                _ => {}
            }
        }
        while desk.commands.try_recv().is_ok() {}
        // Keys travel on the stream and motion may not: each can arrive after the other's last.
        let all_in = arrived.len() == count as usize && keys.len() == expected_keys(count).len();
        if done_sending
            .is_some_and(|done| all_in || now.duration_since(done) > Duration::from_secs(3))
        {
            break;
        }
    }
    let mut latencies: Vec<Duration> = arrived
        .iter()
        .map(|(number, at)| at.duration_since(sent_at[*number as usize]))
        .collect();
    latencies.sort();
    Report {
        sent: count as usize,
        latencies,
        keys,
    }
}

/// The key of the `index`th keystroke: letters A to Z in turn, so their order shows.
fn key_for(index: u32) -> HidUsage {
    let letters = [
        HidUsage::KEY_A,
        HidUsage::KEY_B,
        HidUsage::KEY_C,
        HidUsage::KEY_D,
        HidUsage::KEY_E,
    ];
    letters[index as usize % letters.len()]
}

fn expected_keys(count: u32) -> Vec<HidUsage> {
    (0..count.div_ceil(10)).map(key_for).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn on_a_clean_network_everything_arrives_promptly() {
    for datagrams in [false, true] {
        let report = measure(CLEAN, 300, datagrams).await;
        assert_eq!(report.latencies.len(), report.sent, "every motion arrives");
        assert_eq!(report.keys, expected_keys(300), "every keystroke, in order");
        // Generous, for a busy CI runner: on a quiet machine the median is under a millisecond.
        assert!(
            report.percentile(0.5) < Duration::from_millis(20),
            "median {:?}",
            report.percentile(0.5)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn on_a_lossy_network_keystrokes_still_arrive_in_order() {
    for datagrams in [false, true] {
        let report = measure(NETWORKS[3], 300, datagrams).await;
        assert_eq!(report.keys, expected_keys(300), "every keystroke, in order");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a report, not a check: run with --release --ignored --nocapture"]
async fn report() {
    println!(
        "{:<16} {:<9} {:>9} {:>8} {:>8} {:>8} {:>8}",
        "network", "motion", "delivered", "median", "p90", "p99", "worst"
    );
    for conditions in NETWORKS {
        for datagrams in [false, true] {
            let report = measure(conditions, 2_000, datagrams).await;
            #[expect(clippy::cast_precision_loss, reason = "a share for people to read")]
            let delivered = report.latencies.len() as f64 / report.sent as f64 * 100.0;
            let ms = |duration: Duration| format!("{:.1} ms", duration.as_secs_f64() * 1000.0);
            println!(
                "{:<16} {:<9} {:>8.1}% {:>8} {:>8} {:>8} {:>8}",
                if datagrams { "" } else { conditions.name },
                if datagrams { "datagrams" } else { "stream" },
                delivered,
                ms(report.percentile(0.5)),
                ms(report.percentile(0.9)),
                ms(report.percentile(0.99)),
                ms(report.latencies.last().copied().unwrap_or_default()),
            );
            assert_eq!(
                report.keys,
                expected_keys(2_000),
                "{}: keystrokes",
                conditions.name
            );
        }
    }
}

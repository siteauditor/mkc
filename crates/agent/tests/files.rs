//! Two engines over real QUIC on localhost, each behind the layer that packs and unpacks copied
//! files, with the desktops replaced by channels: files and a folder copied on the desk arrive
//! whole on the laptop, where they are pasted.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use mkc_agent::engine::{Engine, Peer};
use mkc_agent::net_input;
use mkc_agent::platform::{Command, Event, Platform};
use mkc_core::layout::Edge;
use mkc_net::{Fingerprint, Identity, Link, NetEvent, Network, Trust};
use mkc_proto::HidUsage;
use mkc_proto::bundle::FORMAT;
use mkc_proto::message::{Capability, Hello};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

struct Agent {
    engine: Engine<Link>,
    network: Network,
    net: UnboundedReceiver<NetEvent>,
    /// What the files layer passes up from the desktop.
    events: UnboundedReceiver<Event>,
    /// The desktop's ends: what it was told, and what it reports.
    told: UnboundedReceiver<Command>,
    desktop: UnboundedSender<Event>,
    seen: Vec<Command>,
    _done: tokio::sync::oneshot::Sender<()>,
}

impl Agent {
    fn start(name: &str, me: &Identity, peer: (&str, Fingerprint, Edge), staging: PathBuf) -> Self {
        let hello = Hello {
            protocol: 0,
            name: name.into(),
            os: "test".into(),
            version: "0.1.0".into(),
            capabilities: vec![Capability::new("input", 0), Capability::new("clipboard", 1)],
            monitors: Vec::new(),
        };
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (network, net) = Network::start(local, me, Trust::new([peer.1]), hello).unwrap();
        let (to_desktop, told) = unbounded_channel();
        let (desktop, from_desktop) = unbounded_channel();
        let (done_tx, done) = tokio::sync::oneshot::channel();
        let platform = mkc_agent::files::adapt_at(
            Platform {
                commands: to_desktop,
                events: from_desktop,
                monitors: Vec::new(),
                done,
            },
            staging,
        );
        let engine = Engine::new(
            vec![Peer {
                name: peer.0.into(),
                fingerprint: peer.1,
                edge: peer.2,
                since: 0,
                align: mkc_agent::config::Align::Stretch,
            }],
            true,
            vec![HidUsage::CONTROL_LEFT, HidUsage::ESCAPE],
            platform.commands,
        );
        Self {
            engine,
            network,
            net,
            events: platform.events,
            told,
            desktop,
            seen: Vec::new(),
            _done: done_tx,
        }
    }

    fn step(&mut self) {
        while let Ok(event) = self.net.try_recv() {
            if let Some(input) = net_input(event) {
                self.engine.on_net(input, Instant::now());
            }
        }
        while let Ok(event) = self.events.try_recv() {
            self.engine.on_platform(event, Instant::now());
        }
        self.engine.on_tick(Instant::now());
        while let Ok(command) = self.told.try_recv() {
            self.seen.push(command);
        }
    }
}

async fn pump(a: &mut Agent, b: &mut Agent, done: impl Fn(&Agent, &Agent) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(a, b) {
        assert!(
            Instant::now() < deadline,
            "timed out: {:?} / {:?}",
            a.seen,
            b.seen
        );
        a.step();
        b.step();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mkc-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test(flavor = "multi_thread")]
async fn files_copied_on_one_machine_are_pasted_on_the_other() {
    let (desk_id, laptop_id) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let (d, l) = (desk_id.fingerprint(), laptop_id.fingerprint());
    let (from, staging) = (scratch("from"), scratch("staging"));
    let mut desk = Agent::start(
        "desk",
        &desk_id,
        ("laptop", l, Edge::Right),
        scratch("unused"),
    );
    let mut laptop = Agent::start(
        "laptop",
        &laptop_id,
        ("desk", d, Edge::Left),
        staging.clone(),
    );
    let address = laptop.network.local_addr().unwrap().to_string();
    desk.network.keep_dialing(l, Some(address));
    pump(&mut desk, &mut laptop, |a, b| {
        a.engine.peer_states().iter().all(|peer| peer.connected)
            && b.engine.peer_states().iter().all(|peer| peer.connected)
    })
    .await;

    // A report and a folder of photos, three megabytes in all, copied on the desk.
    let report = from.join("report.txt");
    std::fs::write(&report, "the report").unwrap();
    std::fs::create_dir_all(from.join("photos/2026")).unwrap();
    let photo: Vec<u8> = (0..3u32 << 20).map(|byte| (byte % 251) as u8).collect();
    std::fs::write(from.join("photos/2026/a.jpg"), &photo).unwrap();
    desk.desktop
        .send(Event::ClipboardChanged {
            token: 1,
            formats: vec![FORMAT.into()],
        })
        .unwrap();
    pump(&mut desk, &mut laptop, |_, b| {
        b.seen
            .contains(&Command::OfferClipboard(vec![FORMAT.into()]))
    })
    .await;

    // Pasted on the laptop: the desk's desktop is asked for the paths, and gives them.
    laptop
        .desktop
        .send(Event::PasteWanted {
            paste: 4,
            format: FORMAT.into(),
        })
        .unwrap();
    pump(&mut desk, &mut laptop, |a, _| {
        a.seen.iter().any(
            |command| matches!(command, Command::ReadClipboard { format, .. } if format == FORMAT),
        )
    })
    .await;
    let read = desk
        .seen
        .iter()
        .find_map(|command| match command {
            Command::ReadClipboard { read, .. } => Some(*read),
            _ => None,
        })
        .unwrap();
    let paths = format!("{}\n{}", report.display(), from.join("photos").display());
    desk.desktop
        .send(Event::ClipboardRead {
            read,
            data: Ok(paths.into_bytes()),
        })
        .unwrap();
    pump(&mut desk, &mut laptop, |_, b| {
        b.seen
            .iter()
            .any(|command| matches!(command, Command::Paste { paste: 4, .. }))
    })
    .await;

    // The laptop's desktop pastes the paths of the files unpacked there.
    let pasted = laptop
        .seen
        .iter()
        .find_map(|command| match command {
            Command::Paste { paste: 4, data } => data.clone(),
            _ => None,
        })
        .expect("the paste had data");
    let pasted = String::from_utf8(pasted).unwrap();
    let pasted: Vec<PathBuf> = pasted.lines().map(PathBuf::from).collect();
    assert_eq!(pasted.len(), 2, "{pasted:?}");
    assert!(pasted.iter().all(|path| path.starts_with(&staging)));
    assert_eq!(std::fs::read_to_string(&pasted[0]).unwrap(), "the report");
    assert_eq!(std::fs::read(pasted[1].join("2026/a.jpg")).unwrap(), photo);
    for dir in [from, staging] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

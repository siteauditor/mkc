//! The per-session agent: the only always-on mkc process. It runs as the signed-in user and owns
//! capture, injection, networking and the clipboard.
//!
//! [`run`] wires the three parts together: the [`platform`] backend for this desktop, the
//! network from `mkc-net`, and the [`engine`] that decides which machine the pointer is on. The
//! tray, local IPC for the CLI and the settings window arrive in phase 4.

pub mod config;
pub mod engine;
pub mod platform;

use std::fmt::Display;
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use mkc_net::{Identity, NetEvent, Network, Trust};
use mkc_proto::message::{CAP_CLIPBOARD_TEXT, CAP_INPUT, Capability, Hello, PROTOCOL};
use tokio::time::MissedTickBehavior;

use crate::config::Config;
use crate::engine::{Engine, NetInput};

/// How `mkc run` behaves.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Never capture input here: this machine only receives, and on GNOME no capture consent
    /// dialog appears.
    pub receive_only: bool,
}

/// Prints a line to standard error, stamped with the seconds since the agent started.
pub fn log(message: impl Display) {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    eprintln!("[{:>8.3}] {message}", elapsed.as_secs_f64());
}

/// Runs the agent until Ctrl+C.
pub async fn run(config: Config, identity: Identity, options: RunOptions) -> Result<()> {
    config.validate()?;
    let peers = config.engine_peers()?;
    log(format!(
        "mkc {} as \"{}\", key {}",
        env!("CARGO_PKG_VERSION"),
        config.name,
        identity.fingerprint()
    ));
    if peers.is_empty() {
        log("no peers yet: add one with `mkc peer add`");
    }

    let platform = platform::start(&platform::Options {
        edges: peers.iter().map(|peer| peer.edge).collect(),
        receive_only: options.receive_only,
    })
    .await
    .context("starting the desktop backend")?;
    let platform::Platform {
        commands,
        mut events,
        monitors,
        done,
    } = platform;
    let screens: Vec<String> = monitors
        .iter()
        .map(|monitor| {
            format!(
                "{}x{} at ({}, {})",
                monitor.width, monitor.height, monitor.x, monitor.y
            )
        })
        .collect();
    log(format!("monitors: {}", screens.join(", ")));

    let hello = Hello {
        protocol: PROTOCOL,
        name: config.name.clone(),
        os: std::env::consts::OS.into(),
        version: env!("CARGO_PKG_VERSION").into(),
        capabilities: vec![
            Capability::new(CAP_INPUT, 0),
            Capability::new(CAP_CLIPBOARD_TEXT, 0),
        ],
        monitors,
    };
    let trust = Trust::new(peers.iter().map(|peer| peer.fingerprint));
    let listen = SocketAddr::from(([0, 0, 0, 0], config.port));
    let (network, mut net_events) = Network::start(listen, &identity, trust, hello)?;
    log(format!("listening on UDP {listen}"));
    for (peer, entry) in peers.iter().zip(&config.peers) {
        if let Some(address) = &entry.address {
            log(format!("dialing {} at {address}", peer.name));
            network.keep_dialing(peer.fingerprint, address.clone());
        }
    }

    let mut engine = Engine::new(
        peers,
        !options.receive_only,
        config.release_keys()?,
        commands,
    );
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        tokio::select! {
            event = net_events.recv() => match event {
                Some(NetEvent::Notice(notice)) => log(notice),
                Some(event) => {
                    if let Some(input) = net_input(event) {
                        engine.on_net(input, Instant::now());
                    }
                }
                None => break,
            },
            event = events.recv() => match event {
                Some(event) => engine.on_platform(event, Instant::now()),
                None => {
                    log("the desktop backend stopped");
                    break;
                }
            },
            _ = tick.tick() => engine.on_tick(Instant::now()),
            _ = &mut ctrl_c => {
                log("stopping");
                break;
            }
        }
        for note in engine.take_notes() {
            log(note);
        }
    }

    engine.shut_down();
    for note in engine.take_notes() {
        log(note);
    }
    // Dropping the engine closes the command channel; the backend finishes the last commands,
    // releasing whatever it held, and stops.
    drop(engine);
    let _ = tokio::time::timeout(Duration::from_secs(2), done).await;
    network.close();
    let _ = tokio::time::timeout(Duration::from_secs(1), network.wait_idle()).await;
    Ok(())
}

/// What a network event means to the engine; notices, which are only logged, mean nothing.
pub fn net_input(event: NetEvent) -> Option<NetInput<mkc_net::Link>> {
    Some(match event {
        NetEvent::Up(link) => NetInput::Up {
            peer: link.peer(),
            link,
        },
        NetEvent::Down { peer, id, .. } => NetInput::Down { peer, id },
        NetEvent::Message { peer, id, message } => NetInput::Message { peer, id, message },
        NetEvent::Transfer { peer, id, transfer } => NetInput::Transfer { peer, id, transfer },
        NetEvent::Notice(_) => return None,
    })
}

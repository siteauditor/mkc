//! The per-session agent: the only always-on mkc process. It runs as the signed-in user and owns
//! capture, injection, networking, the clipboard and the tray icon.
//!
//! [`run`] wires the parts together: the [`platform`] backend for this desktop, the network from
//! `mkc-net`, and the [`engine`] that decides which machine the pointer is on. The CLI reaches
//! the running agent through [`ipc`] to ask its [`status`], reload its settings or stop it.

pub mod config;
pub mod engine;
pub mod install;
pub mod ipc;
mod log;
pub mod platform;
pub mod status;
mod tray;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use mkc_net::{Identity, NetEvent, Network, Trust};
use mkc_proto::message::{CAP_CLIPBOARD_TEXT, CAP_INPUT, Capability, Hello, PROTOCOL};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::config::{Config, Paths};
use crate::engine::{Engine, NetInput, Pointer};
use crate::ipc::{Incoming, Request, Response};
pub use crate::log::log;
use crate::status::Status;
use crate::tray::Tray;

/// How the agent runs.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Never capture input here: this machine only receives, and on GNOME no capture consent
    /// dialog appears.
    pub receive_only: bool,
    /// Write the log to this file, as a background agent does, rather than to standard error.
    pub log_file: Option<PathBuf>,
}

/// Why a session ended.
enum Outcome {
    Stop,
    Reload,
}

/// Runs the agent until it is stopped: by Ctrl+C, `mkc stop`, the tray's Quit or, on Linux, the
/// service manager. `mkc peer add` and `mkc peer remove` make it start over with the new
/// settings.
pub async fn run(paths: &Paths, options: &RunOptions) -> Result<()> {
    if let Some(file) = &options.log_file {
        log::to_file(file)?;
        log::panics();
    }
    // A background agent has no terminal: its errors must reach the log too.
    let server = match ipc::Server::bind().await {
        Ok(server) => server,
        Err(err) => {
            log(format!("{err:#}"));
            return Err(err);
        }
    };
    let (requests_tx, mut requests) = mpsc::channel(8);
    let endpoint = server.serve(requests_tx);
    let started = Instant::now();
    let mut tray = Tray::start().await;
    loop {
        let config = Config::load_or_new(&paths.config)?;
        let identity = Identity::load_or_create(&paths.key)?;
        let session = Session {
            config: &config,
            identity: &identity,
            options,
            started,
        };
        match session.run(&mut requests, &mut tray).await? {
            Outcome::Stop => break,
            Outcome::Reload => log("reloading the settings"),
        }
    }
    drop(endpoint);
    Ok(())
}

/// One run of the agent with one set of settings.
struct Session<'a> {
    config: &'a Config,
    identity: &'a Identity,
    options: &'a RunOptions,
    started: Instant,
}

impl Session<'_> {
    async fn run(
        &self,
        requests: &mut mpsc::Receiver<Incoming>,
        tray: &mut Option<Tray>,
    ) -> Result<Outcome> {
        let config = self.config;
        config.validate()?;
        let peers = config.engine_peers()?;
        log(format!(
            "mkc {} as \"{}\", key {}",
            env!("CARGO_PKG_VERSION"),
            config.name,
            self.identity.fingerprint()
        ));
        if peers.is_empty() {
            log("no peers yet: add one with `mkc peer add`");
        }

        // The desktop may ask the user for consent first; meanwhile the CLI still gets answers.
        let desktop = platform::Options {
            edges: peers.iter().map(|peer| peer.edge).collect(),
            receive_only: self.options.receive_only,
        };
        let starting = platform::start(&desktop);
        tokio::pin!(starting);
        let platform = loop {
            tokio::select! {
                platform = &mut starting => {
                    break platform.context("starting the desktop backend")?;
                }
                Some(incoming) = requests.recv() => {
                    let status = self.status(Pointer::Here, Vec::new(), true);
                    if let Some(outcome) = self.answer(incoming, status) {
                        return Ok(outcome);
                    }
                }
                () = quit_requested(tray) => return Ok(Outcome::Stop),
            }
        };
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
        let (network, mut net_events) = Network::start(listen, self.identity, trust, hello)?;
        log(format!("listening on UDP {listen}"));
        for (peer, entry) in peers.iter().zip(&config.peers) {
            if let Some(address) = &entry.address {
                log(format!("dialing {} at {address}", peer.name));
                network.keep_dialing(peer.fingerprint, address.clone());
            }
        }

        let mut engine = Engine::new(
            peers,
            !self.options.receive_only,
            config.release_keys()?,
            commands,
        );
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let stopping = stop_signal();
        tokio::pin!(stopping);
        let mut shown = None;
        let outcome = loop {
            let summary = status::summary(&engine.pointer(), &engine.peer_states());
            if shown.as_ref() != Some(&summary) {
                if let Some(tray) = tray {
                    tray.show(summary.0, &summary.1).await;
                }
                shown = Some(summary);
            }
            tokio::select! {
                event = net_events.recv() => match event {
                    Some(NetEvent::Notice(notice)) => log(notice),
                    Some(event) => {
                        if let Some(input) = net_input(event) {
                            engine.on_net(input, Instant::now());
                        }
                    }
                    None => break Outcome::Stop,
                },
                event = events.recv() => match event {
                    Some(event) => engine.on_platform(event, Instant::now()),
                    None => {
                        log("the desktop backend stopped");
                        break Outcome::Stop;
                    }
                },
                _ = tick.tick() => engine.on_tick(Instant::now()),
                Some(incoming) = requests.recv() => {
                    let status = self.status(engine.pointer(), engine.peer_states(), false);
                    if let Some(outcome) = self.answer(incoming, status) {
                        break outcome;
                    }
                }
                () = quit_requested(tray) => {
                    log("stopping: Quit in the tray menu");
                    break Outcome::Stop;
                }
                () = &mut stopping => {
                    log("stopping");
                    break Outcome::Stop;
                }
            }
            for note in engine.take_notes() {
                log(note);
            }
        };

        engine.shut_down();
        for note in engine.take_notes() {
            log(note);
        }
        // Dropping the engine closes the command channel; the backend finishes the last
        // commands, releasing whatever it held, and stops.
        drop(engine);
        let _ = tokio::time::timeout(Duration::from_secs(2), done).await;
        network.close();
        let _ = tokio::time::timeout(Duration::from_secs(1), network.wait_idle()).await;
        Ok(outcome)
    }

    fn status(&self, pointer: Pointer, peers: Vec<engine::PeerState>, starting: bool) -> Status {
        let peers = if peers.is_empty() {
            // Before the engine runs, every configured peer is simply not connected yet.
            self.config
                .peers
                .iter()
                .map(|peer| engine::PeerState {
                    name: peer.name.clone(),
                    edge: peer.edge.clone(),
                    connected: false,
                    round_trip_ms: None,
                })
                .collect()
        } else {
            peers
        };
        Status {
            name: self.config.name.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
            fingerprint: self.identity.fingerprint().to_string(),
            port: self.config.port,
            uptime_s: self.started.elapsed().as_secs(),
            starting,
            pointer,
            peers,
            log: self
                .options
                .log_file
                .as_ref()
                .map(|file| file.display().to_string()),
        }
    }

    /// Answers a request from the CLI; `Some` ends the session.
    fn answer(&self, incoming: Incoming, status: Status) -> Option<Outcome> {
        let (response, outcome) = match incoming.request {
            Request::Status => (Response::Status(status), None),
            Request::Reload => (Response::Done, Some(Outcome::Reload)),
            Request::Stop => {
                log("stopping: `mkc stop`");
                (Response::Done, Some(Outcome::Stop))
            }
        };
        let _ = incoming.reply.send(response);
        outcome
    }
}

/// Resolves when the tray's Quit is picked; never without a tray.
async fn quit_requested(tray: &mut Option<Tray>) {
    match tray {
        Some(tray) => tray.quit_requested().await,
        None => std::future::pending().await,
    }
}

/// Resolves on Ctrl+C or, on Linux, the service manager's SIGTERM.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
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

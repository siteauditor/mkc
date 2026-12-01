//! The per-session agent: the only always-on mkc process. It runs as the signed-in user and owns
//! capture, injection, networking, the clipboard and the tray icon.
//!
//! [`run`] wires the parts together: the [`platform`] backend for this desktop, the network and
//! discovery from `mkc-net`, and the [`engine`] that decides which machine the pointer is on. The
//! CLI reaches the running agent through [`ipc`] to ask its [`status`], pair it with another
//! machine, reload its settings or stop it.

pub mod config;
pub mod engine;
pub mod install;
pub mod ipc;
pub mod keys;
mod log;
pub mod pairing;
pub mod platform;
#[cfg(windows)]
pub mod service;
pub mod status;
mod tray;

use std::cell::{Ref, RefCell};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use mkc_core::layout::Edge;
use mkc_core::tray::Pick;
use mkc_net::{
    Advert, Discovery, Fingerprint, Identity, Link, Nearby, NetEvent, Network, Paired, PairingCode,
    Sighting, Trust,
};
use mkc_proto::message::{
    CAP_CLIPBOARD, CAP_DATAGRAMS, CAP_INPUT, Capability, Hello, Monitor, PROTOCOL,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::MissedTickBehavior;

use crate::config::{Config, Paths, edge_name, parse_edge, with_port};
use crate::engine::{Engine, NetInput, Pointer};
use crate::ipc::{Incoming, Request, Response};
pub use crate::log::log;
use crate::pairing::{NearbyMachine, PairState, Pairing};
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
    /// Run as the system account, started by mkc's Windows service, with the service's files:
    /// mkc then follows input to the lock screen, the sign-in screen and admin prompts.
    pub system: bool,
}

/// Why a request that changes whom mkc trusts was refused: mkc runs as a Windows service here,
/// and the client is not an elevated administrator.
const NEEDS_ADMINISTRATOR: &str = "mkc runs as a Windows service on this PC, so changing whom \
                                   it trusts takes an administrator: run this in a terminal \
                                   opened with Run as administrator";

/// Why a session ended.
enum Outcome {
    Stop,
    Reload,
}

/// What the session does after answering the CLI.
enum Then {
    Continue,
    End(Outcome),
    /// The settings file changed: apply it, live where possible.
    Apply,
}

/// Runs the agent until it is stopped: by Ctrl+C, `mkc stop`, the tray's Quit or, on Linux, the
/// service manager. A pairing, `mkc peer add` and `mkc peer remove` make it start over with the
/// new settings.
pub async fn run(paths: &Paths, options: &RunOptions) -> Result<()> {
    #[cfg(windows)]
    if options.system {
        // The installer secured the folder; this keeps it so if it was made again.
        if let Some(dir) = paths.config.parent() {
            std::fs::create_dir_all(dir)
                .and_then(|()| {
                    mkc_platform_windows::security::protect_dir(dir).map_err(std::io::Error::other)
                })
                .with_context(|| format!("securing {}", dir.display()))?;
        }
    } else if mkc_platform_windows::service::installed() {
        // The service's mkc runs in this session already, with this PC's settings.
        bail!(
            "mkc runs as a Windows service on this PC, set up by `mkc install --system`; \
             `mkc status` shows it"
        );
    }
    if let Some(file) = &options.log_file {
        log::to_file(file)?;
        log::panics();
    }
    // A background agent has no terminal: its errors must reach the log too.
    let server = match ipc::Server::bind(options.system).await {
        Ok(server) => server,
        Err(err) => {
            log(format!("{err:#}"));
            return Err(err);
        }
    };
    let (requests_tx, mut requests) = mpsc::channel(8);
    let endpoint = server.serve(requests_tx);
    let started = Instant::now();
    let mut tray = Tray::start(options.system).await;
    // Settings written before mkc kept them private may still be open to other users.
    if let Err(err) = mkc_core::files::keep_private(&paths.config) {
        log(format!(
            "could not make {} private: {err}",
            paths.config.display()
        ));
    }
    let mut pairing = Pairing::default();
    const FIRST_PAUSE: Duration = Duration::from_secs(10);
    let mut pause = FIRST_PAUSE;
    loop {
        let began = Instant::now();
        let outcome = async {
            let config = Config::load_or_new(&paths.config)?;
            let identity = if options.system {
                keys::load_or_create_for_machine(&paths.key)?
            } else {
                keys::load_or_create(&paths.key)?
            };
            let session = Session {
                settings: RefCell::new(config),
                config_path: &paths.config,
                identity: &identity,
                options,
                started,
            };
            session.run(&mut requests, &mut tray, &mut pairing).await
        }
        .await;
        match outcome {
            Ok(Outcome::Stop) => break,
            Ok(Outcome::Reload) => {
                pause = FIRST_PAUSE;
                log("reloading the settings");
            }
            // Nothing restarts mkc on Windows, so it tries again itself, more slowly each time.
            Err(err) => {
                // A session that ran a while before failing starts the pauses over.
                if began.elapsed() > Duration::from_secs(300) {
                    pause = FIRST_PAUSE;
                }
                let error = format!("{err:#}");
                log(format!(
                    "mkc stopped working: {error}. Trying again in {} s",
                    pause.as_secs()
                ));
                if wait_to_retry(pause, &error, &mut requests, &mut tray, &pairing).await {
                    break;
                }
                pause = (pause * 3).min(Duration::from_secs(300));
            }
        }
    }
    drop(endpoint);
    Ok(())
}

/// Waits `pause` before trying again, still answering the CLI; true if asked to stop meanwhile.
async fn wait_to_retry(
    pause: Duration,
    error: &str,
    requests: &mut mpsc::Receiver<Incoming>,
    tray: &mut Option<Tray>,
    pairing: &Pairing,
) -> bool {
    let waited = tokio::time::sleep(pause);
    tokio::pin!(waited);
    loop {
        tokio::select! {
            () = &mut waited => return false,
            Some(incoming) = requests.recv() => {
                let (response, stop) = match incoming.request {
                    Request::Stop if incoming.privileged => (Response::Done, true),
                    Request::PairPoll => (
                        Response::Pairing(pairing.state(Instant::now()).seen_by(incoming.privileged)),
                        false,
                    ),
                    _ => (
                        Response::Error {
                            message: format!(
                                "mkc is about to try again after an error: {error}"
                            ),
                        },
                        false,
                    ),
                };
                let _ = incoming.reply.send(response);
                if stop {
                    log("stopping: `mkc stop`");
                    return true;
                }
            }
            () = quit_requested(tray) => {
                log("stopping: Quit in the tray menu");
                return true;
            }
        }
    }
}

/// Listens on `listen`. Right after a reload the previous session's endpoint may still hold the
/// port for a few seconds, while its last connections drain, so this waits for it.
async fn start_network(
    listen: SocketAddr,
    identity: &Identity,
    trust: &Trust,
    hello: &Hello,
) -> Result<(Network, mpsc::UnboundedReceiver<NetEvent>)> {
    let mut waited = false;
    for _ in 0..100 {
        match Network::start(listen, identity, trust.clone(), hello.clone()) {
            Err(err) if port_in_use(&err) => {
                if !waited {
                    log(format!("waiting for UDP {listen} to be free"));
                    waited = true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            started => return started,
        }
    }
    Network::start(listen, identity, trust.clone(), hello.clone())
}

fn port_in_use(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|err| err.kind() == std::io::ErrorKind::AddrInUse)
    })
}

/// One run of the agent, whose settings change live where they can.
struct Session<'a> {
    settings: RefCell<Config>,
    /// Where the settings live, for a pairing to write them.
    config_path: &'a Path,
    identity: &'a Identity,
    options: &'a RunOptions,
    started: Instant,
}

/// What a running session knows of the network around it, for pairing and discovery.
struct Neighbourhood {
    network: Network,
    discovery: Option<Discovery>,
    nearby: HashMap<Fingerprint, Nearby>,
    /// Where pairings this machine joined report back.
    joined: mpsc::UnboundedSender<Joined>,
}

impl Neighbourhood {
    fn announce_pairing(&self, open: bool) {
        if let Some(discovery) = &self.discovery
            && let Err(err) = discovery.set_pairing(open)
        {
            log(format!("could not announce the pairing code: {err:#}"));
        }
    }

    fn machines(&self, config: &Config) -> Vec<NearbyMachine> {
        let mut machines: Vec<NearbyMachine> = self
            .nearby
            .values()
            .map(|nearby| NearbyMachine::new(nearby, config))
            .collect();
        machines.sort_by(|a, b| a.name.cmp(&b.name));
        machines
    }
}

/// Where to find the machine to pair with.
enum Target {
    /// A machine discovery found.
    Nearby {
        fingerprint: Fingerprint,
        addresses: Vec<SocketAddr>,
    },
    /// An address the user gave, as `host:port`.
    Address(String),
}

/// A pairing this machine joined, which ended: the CLI waits on `reply`.
struct Joined {
    reply: oneshot::Sender<Response>,
    edge: Edge,
    result: Result<Paired>,
}

const STILL_STARTING: &str =
    "mkc is still starting: the desktop may be asking for permission. Try again in a moment.";

impl Session<'_> {
    fn config(&self) -> Ref<'_, Config> {
        self.settings.borrow()
    }

    async fn run(
        &self,
        requests: &mut mpsc::Receiver<Incoming>,
        tray: &mut Option<Tray>,
        pairing: &mut Pairing,
    ) -> Result<Outcome> {
        let config = self.config().clone();
        config.validate()?;
        let peers = config.engine_peers()?;
        log(format!(
            "mkc {} as \"{}\", key {}",
            env!("CARGO_PKG_VERSION"),
            config.name,
            self.identity.fingerprint()
        ));
        if peers.is_empty() {
            log("no peers yet: pair with one using `mkc pair`");
        }

        // The desktop may ask the user for consent first; meanwhile the CLI still gets answers.
        let desktop = platform::Options {
            edges: peers.iter().map(|peer| peer.edge).collect(),
            receive_only: self.options.receive_only,
            follow_desktop: self.options.system,
        };
        // Linux captures only through a session made at the start, with the user's consent.
        let capturing = !cfg!(target_os = "linux") || !desktop.edges.is_empty();
        let starting = platform::start(&desktop);
        tokio::pin!(starting);
        let platform = loop {
            tokio::select! {
                platform = &mut starting => {
                    break platform.context("starting the desktop backend")?;
                }
                Some(incoming) = requests.recv() => {
                    let status =
                        self.status(Pointer::Here, Vec::new(), Vec::new(), Vec::new(), true);
                    match self.answer(incoming, status, pairing, None) {
                        Then::Continue => {}
                        Then::End(outcome) => return Ok(outcome),
                        // Nothing runs yet to apply the settings to: start again with them.
                        Then::Apply => return Ok(Outcome::Reload),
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
        let here = monitors.clone();

        let hello = Hello {
            protocol: PROTOCOL,
            name: config.name.clone(),
            os: std::env::consts::OS.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            capabilities: vec![
                Capability::new(CAP_INPUT, 0),
                Capability::new(CAP_CLIPBOARD, 0),
                Capability::new(CAP_DATAGRAMS, 0),
            ],
            monitors,
        };
        let trust = Trust::new(peers.iter().map(|peer| peer.fingerprint));
        let listen = SocketAddr::from(([0, 0, 0, 0], config.port));
        let (network, mut net_events) =
            start_network(listen, self.identity, &trust, &hello).await?;
        log(format!("listening on UDP {listen}"));
        for (peer, entry) in peers.iter().zip(&config.peers) {
            if let Some(address) = &entry.address {
                log(format!("dialing {} at {address}", peer.name));
                network.keep_dialing(peer.fingerprint, Some(address.clone()));
            }
        }
        let advert = Advert {
            fingerprint: self.identity.fingerprint(),
            name: config.name.clone(),
            os: std::env::consts::OS.into(),
            port: config.port,
            pairing: false,
        };
        let (discovery, mut sightings) = match Discovery::start(advert) {
            Ok((discovery, sightings)) => (Some(discovery), Some(sightings)),
            Err(err) => {
                log(format!("not looking for mkc on the network: {err:#}"));
                (None, None)
            }
        };
        let (joined, mut joins) = mpsc::unbounded_channel();
        let mut hood = Neighbourhood {
            network,
            discovery,
            nearby: HashMap::new(),
            joined,
        };
        // A code shown before the restart stays shown.
        if let Some((code, _)) = &pairing.open {
            hood.network.open_pairing(
                code.clone(),
                pairing::about(&config, None),
                pairing::check(&config),
            );
            hood.announce_pairing(true);
        }

        let mut engine = Engine::new(
            peers,
            !self.options.receive_only,
            config.release_keys()?,
            commands,
        );
        engine.set_clipboard(config.clipboard.settings());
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
                    Some(NetEvent::Paired(paired)) => {
                        if self.paired_here(&paired, pairing, &hood)
                            && !self.apply_settings(&mut engine, &mut hood, &trust, capturing)
                        {
                            break Ok(Outcome::Reload);
                        }
                    }
                    Some(NetEvent::PairingFailed(reason)) => {
                        log(format!("pairing failed: {reason}"));
                        hood.announce_pairing(false);
                        pairing.close(PairState::Failed { reason });
                    }
                    Some(event) => {
                        if let Some(input) = net_input(event) {
                            engine.on_net(input, Instant::now());
                        }
                    }
                    None => break Ok(Outcome::Stop),
                },
                event = events.recv() => match event {
                    Some(event) => engine.on_platform(event, Instant::now()),
                    // GNOME once ended mkc's session while a login settled: try again then.
                    None => break Err(anyhow!("the desktop ended mkc's session")),
                },
                _ = tick.tick() => {
                    let now = Instant::now();
                    engine.on_tick(now);
                    if pairing.open.as_ref().is_some_and(|(_, until)| now >= *until) {
                        log("the pairing code expired unused");
                        hood.network.close_pairing();
                        hood.announce_pairing(false);
                        pairing.close(PairState::Expired);
                    }
                }
                Some(sighting) = next_sighting(&mut sightings) => self.sighted(sighting, &mut hood),
                Some(joined) = joins.recv() => {
                    if self.joined(joined, pairing)
                        && !self.apply_settings(&mut engine, &mut hood, &trust, capturing)
                    {
                        break Ok(Outcome::Reload);
                    }
                }
                Some(incoming) = requests.recv() => {
                    let status = self.status(
                        engine.pointer(),
                        engine.peer_states(),
                        hood.machines(&self.config()),
                        here.clone(),
                        false,
                    );
                    match self.answer(incoming, status, pairing, Some(&mut hood)) {
                        Then::Continue => {}
                        Then::End(outcome) => break Ok(outcome),
                        Then::Apply => {
                            if !self.apply_settings(&mut engine, &mut hood, &trust, capturing) {
                                break Ok(Outcome::Reload);
                            }
                        }
                    }
                }
                () = quit_requested(tray) => {
                    log("stopping: Quit in the tray menu");
                    break Ok(Outcome::Stop);
                }
                () = &mut stopping => {
                    log("stopping");
                    break Ok(Outcome::Stop);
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
        let Neighbourhood {
            network, discovery, ..
        } = hood;
        // Withdraw the announcement before the endpoint goes.
        drop(discovery);
        network.close();
        let _ = tokio::time::timeout(Duration::from_secs(1), network.wait_idle()).await;
        network.released().await;
        outcome
    }

    fn status(
        &self,
        pointer: Pointer,
        peers: Vec<engine::PeerState>,
        nearby: Vec<NearbyMachine>,
        monitors: Vec<Monitor>,
        starting: bool,
    ) -> Status {
        let config = self.config();
        let peers = if peers.is_empty() {
            // Before the engine runs, every configured peer is simply not connected yet.
            config
                .peers
                .iter()
                .map(|peer| engine::PeerState {
                    name: peer.name.clone(),
                    fingerprint: peer.fingerprint.clone(),
                    edge: peer.edge.clone(),
                    connected: false,
                    round_trip_ms: None,
                    os: None,
                    monitors: Vec::new(),
                })
                .collect()
        } else {
            peers
        };
        Status {
            name: config.name.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
            fingerprint: self.identity.fingerprint().to_string(),
            port: config.port,
            monitors,
            uptime_s: self.started.elapsed().as_secs(),
            starting,
            pointer,
            peers,
            nearby,
            clipboard: config.clipboard.clone(),
            system: self.options.system,
            log: self
                .options
                .log_file
                .as_ref()
                .map(|file| file.display().to_string()),
        }
    }

    /// Answers a request from the CLI; `Some` ends the session. Pairing and the list of nearby
    /// machines need the network, which `hood` holds once the desktop has started.
    fn answer(
        &self,
        incoming: Incoming,
        status: Status,
        pairing: &mut Pairing,
        hood: Option<&mut Neighbourhood>,
    ) -> Then {
        let Incoming {
            request,
            reply,
            privileged,
        } = incoming;
        let (response, outcome) = match (request, hood) {
            // Pairing adds a machine that may type here; on the service's pipe, which anyone
            // signed in may reach, that takes an administrator. So does stopping mkc.
            (Request::PairOpen | Request::PairJoin { .. } | Request::Stop, _) if !privileged => (
                Response::Error {
                    message: NEEDS_ADMINISTRATOR.into(),
                },
                Then::Continue,
            ),
            (
                Request::PairJoin {
                    fingerprint,
                    address,
                    code,
                    edge,
                },
                Some(hood),
            ) => {
                // The answer goes out when the pairing ends.
                self.join(hood, fingerprint, address, &code, &edge, reply);
                return Then::Continue;
            }
            (Request::Status, _) => (Response::Status(status), Then::Continue),
            (Request::Reload, _) => (Response::Done, Then::Apply),
            (Request::Stop, _) => {
                log("stopping: `mkc stop`");
                (Response::Done, Then::End(Outcome::Stop))
            }
            (Request::PairPoll, _) => (
                Response::Pairing(pairing.state(Instant::now()).seen_by(privileged)),
                Then::Continue,
            ),
            (Request::PairClose, hood) => {
                if let Some(hood) = hood {
                    hood.network.close_pairing();
                    hood.announce_pairing(false);
                }
                pairing.close(PairState::Idle);
                (Response::Done, Then::Continue)
            }
            (Request::PeerSetEdge { name, edge }, _) => {
                let done = format!("moved {name} beyond the {edge} edge");
                self.edit_settings(&done, |config| config.move_peer(&name, parse_edge(&edge)?))
            }
            (Request::PeerRemove { name }, _) => {
                let done = format!("no longer trusting {name}");
                self.edit_settings(&done, |config| {
                    ensure!(config.remove_peer(&name), "no peer is named {name}");
                    Ok(())
                })
            }
            (Request::ClipboardSet { share, max_mb }, _) => {
                let done = match (share, max_mb) {
                    (Some(false), _) => "stopped sharing the clipboard".to_owned(),
                    (_, Some(mb)) => format!("sharing clipboard copies up to {mb} MB"),
                    _ => "sharing the clipboard".to_owned(),
                };
                self.edit_settings(&done, |config| {
                    if let Some(share) = share {
                        config.clipboard.share = share;
                    }
                    if let Some(max_mb) = max_mb {
                        config.clipboard.max_mb = max_mb;
                    }
                    config.validate()
                })
            }
            (Request::PairOpen, Some(hood)) => (self.open_pairing(pairing, hood), Then::Continue),
            (Request::Nearby, Some(hood)) => (
                Response::Nearby {
                    machines: hood.machines(&self.config()),
                },
                Then::Continue,
            ),
            (Request::PairOpen | Request::Nearby | Request::PairJoin { .. }, None) => (
                Response::Error {
                    message: STILL_STARTING.into(),
                },
                Then::Continue,
            ),
        };
        let _ = reply.send(response);
        outcome
    }

    /// Changes the settings file, for the session to apply, and logs `done`. A change that
    /// changes nothing, such as a machine dropped back on its own edge, writes nothing.
    fn edit_settings(
        &self,
        done: &str,
        change: impl FnOnce(&mut Config) -> Result<()>,
    ) -> (Response, Then) {
        let edited = Config::load_or_new(self.config_path).and_then(|before| {
            let mut config = before.clone();
            change(&mut config)?;
            if config == before {
                return Ok(false);
            }
            config.save(self.config_path)?;
            Ok(true)
        });
        match edited {
            Ok(false) => (Response::Done, Then::Continue),
            Ok(true) => {
                log(done);
                (Response::Done, Then::Apply)
            }
            Err(err) => (
                Response::Error {
                    message: format!("{err:#}"),
                },
                Then::Continue,
            ),
        }
    }

    /// Reads the settings file again and applies it to the running session, live where it can.
    /// False when the session must start over instead.
    fn apply_settings(
        &self,
        engine: &mut Engine<Link>,
        hood: &mut Neighbourhood,
        trust: &Trust,
        capturing: bool,
    ) -> bool {
        let applied = Config::load_or_new(self.config_path)
            .and_then(|new| self.apply(new, engine, hood, trust, capturing));
        match applied {
            Ok(true) => {
                log("applied the new settings");
                true
            }
            Ok(false) => false,
            Err(err) => {
                log(format!(
                    "kept the settings in use; the new ones do not work: {err:#}"
                ));
                true
            }
        }
    }

    /// Applies `new` to the running session if only the peers or the clipboard settings
    /// changed: peers may come, go or move to another edge. False when anything else changed, or when a machine without
    /// capture now needs it, which takes a new session and on GNOME the user's consent.
    fn apply(
        &self,
        new: Config,
        engine: &mut Engine<Link>,
        hood: &mut Neighbourhood,
        trust: &Trust,
        capturing: bool,
    ) -> Result<bool> {
        new.validate()?;
        let old = self.config().clone();
        if new.name != old.name || new.port != old.port || new.release_keys != old.release_keys {
            return Ok(false);
        }
        let peers = new.engine_peers()?;
        if !capturing && !self.options.receive_only && !peers.is_empty() {
            return Ok(false);
        }
        for gone in old
            .engine_peers()?
            .iter()
            .filter(|old| !peers.iter().any(|peer| peer.fingerprint == old.fingerprint))
        {
            trust.remove(&gone.fingerprint);
            hood.network.forget(&gone.fingerprint);
        }
        for (peer, entry) in peers.iter().zip(&new.peers) {
            trust.insert(peer.fingerprint);
            hood.network
                .keep_dialing(peer.fingerprint, entry.address.clone());
            if let Some(nearby) = hood.nearby.get(&peer.fingerprint) {
                hood.network
                    .found(peer.fingerprint, nearby.addresses.clone());
            }
        }
        engine.set_peers(peers, Instant::now());
        engine.set_clipboard(new.clipboard.settings());
        *self.settings.borrow_mut() = new;
        Ok(true)
    }

    /// Shows a fresh pairing code, replacing any code shown before.
    fn open_pairing(&self, pairing: &mut Pairing, hood: &Neighbourhood) -> Response {
        let code = match PairingCode::random() {
            Ok(code) => code,
            Err(err) => {
                return Response::Error {
                    message: format!("{err:#}"),
                };
            }
        };
        hood.network.open_pairing(
            code.clone(),
            pairing::about(&self.config(), None),
            pairing::check(&self.config()),
        );
        hood.announce_pairing(true);
        log("showing a pairing code");
        pairing.open = Some((code.clone(), Instant::now() + pairing::OPEN_FOR));
        pairing.last = None;
        Response::PairOpened {
            code: code.to_string(),
            seconds: pairing::OPEN_FOR.as_secs(),
        }
    }

    /// Starts pairing with a machine that shows `code`, which sits beyond `edge` of this
    /// desktop. The answer reaches the CLI when the pairing ends.
    fn join(
        &self,
        hood: &Neighbourhood,
        fingerprint: Option<String>,
        address: Option<String>,
        code: &str,
        edge: &str,
        reply: oneshot::Sender<Response>,
    ) {
        let prepared = (|| {
            let code: PairingCode = code.parse()?;
            let edge = parse_edge(edge)?;
            let target = match (fingerprint, address) {
                (Some(fingerprint), _) => {
                    let fingerprint: Fingerprint = fingerprint.parse()?;
                    let nearby = hood
                        .nearby
                        .get(&fingerprint)
                        .context("that machine is no longer announcing itself")?;
                    ensure!(
                        !nearby.addresses.is_empty(),
                        "{} announces no IPv4 address",
                        nearby.name
                    );
                    // Make sure this machine has room for it before asking it.
                    self.config()
                        .clone()
                        .add_paired(&nearby.name, fingerprint, edge, None)?;
                    Target::Nearby {
                        fingerprint,
                        addresses: nearby.addresses.clone(),
                    }
                }
                (None, Some(address)) => {
                    if let Some(peer) = self
                        .config()
                        .peers
                        .iter()
                        .find(|peer| peer.edge == edge_name(edge))
                    {
                        bail!(
                            "{} already sits beyond the {} edge: remove it with `mkc peer \
                             remove {}`, or choose another edge",
                            peer.name,
                            edge_name(edge),
                            peer.name
                        );
                    }
                    Target::Address(with_port(&address))
                }
                (None, None) => bail!("no machine to pair with"),
            };
            anyhow::Ok((code, edge, target))
        })();
        let (code, edge, target) = match prepared {
            Ok(prepared) => prepared,
            Err(err) => {
                let _ = reply.send(Response::Error {
                    message: format!("{err:#}"),
                });
                return;
            }
        };
        let network = hood.network.clone();
        let about = pairing::about(&self.config(), Some(edge.opposite()));
        let joined = hood.joined.clone();
        tokio::spawn(async move {
            let result = async {
                let (addresses, expected) = match target {
                    Target::Nearby {
                        fingerprint,
                        addresses,
                    } => (addresses, Some(fingerprint)),
                    Target::Address(address) => {
                        let addresses: Vec<SocketAddr> = tokio::net::lookup_host(&address)
                            .await
                            .with_context(|| format!("looking up {address}"))?
                            .filter(SocketAddr::is_ipv4)
                            .collect();
                        ensure!(!addresses.is_empty(), "{address} has no IPv4 address");
                        (addresses, None)
                    }
                };
                let paired = network.pair(&addresses, &code, &about).await?;
                if let Some(expected) = expected
                    && expected != paired.peer
                {
                    // The code proved this key; the announcement claimed another.
                    log(format!(
                        "{} announced key {expected} but paired with {}",
                        paired.about.name, paired.peer
                    ));
                }
                Ok(paired)
            }
            .await;
            let _ = joined.send(Joined {
                reply,
                edge,
                result,
            });
        });
    }

    /// A machine paired with the code this one showed: remember it, then start over trusting it.
    fn paired_here(&self, paired: &Paired, pairing: &mut Pairing, hood: &Neighbourhood) -> bool {
        hood.announce_pairing(false);
        // The machine that joined does the dialing; discovery finds it again if need be.
        let remembered = paired
            .about
            .edge
            .context("the other machine did not say where it sits")
            .and_then(|edge| pairing::remember(self.config_path, paired, edge, None));
        match remembered {
            Ok(remembered) => {
                log(format!(
                    "paired with {} ({}), key {}, at {}",
                    paired.about.name, paired.about.os, paired.peer, paired.address
                ));
                pairing.close(remembered.state);
                remembered.changed
            }
            Err(err) => {
                log(format!(
                    "could not keep the pairing with {}: {err:#}",
                    paired.about.name
                ));
                pairing.close(PairState::Failed {
                    reason: format!("{err:#}"),
                });
                false
            }
        }
    }

    /// A pairing this machine joined ended: remember the other machine, tell the CLI, and start
    /// over trusting it.
    fn joined(&self, joined: Joined, pairing: &mut Pairing) -> bool {
        let Joined {
            reply,
            edge,
            result,
        } = joined;
        let remembered = result.and_then(|paired| {
            let remembered = pairing::remember(
                self.config_path,
                &paired,
                edge,
                Some(paired.address.to_string()),
            )?;
            log(format!(
                "paired with {} ({}), key {}, at {}",
                paired.about.name, paired.about.os, paired.peer, paired.address
            ));
            Ok(remembered)
        });
        match remembered {
            Ok(remembered) => {
                let _ = reply.send(Response::Pairing(remembered.state.clone()));
                pairing.last = Some(remembered.state);
                remembered.changed
            }
            Err(err) => {
                log(format!("pairing failed: {err:#}"));
                let _ = reply.send(Response::Error {
                    message: format!("{err:#}"),
                });
                false
            }
        }
    }

    /// Discovery saw a machine come or go. A paired machine's addresses go to the dialer.
    fn sighted(&self, sighting: Sighting, hood: &mut Neighbourhood) {
        match sighting {
            // The first answers about a machine may come before its addresses.
            Sighting::Seen(nearby) if nearby.addresses.is_empty() => {
                hood.nearby.entry(nearby.fingerprint).or_insert(nearby);
            }
            Sighting::Seen(nearby) => {
                let moved = hood
                    .nearby
                    .get(&nearby.fingerprint)
                    .is_none_or(|seen| seen.addresses != nearby.addresses);
                let config = self.config();
                if let Some(peer) = config.peer_with(&nearby.fingerprint) {
                    if moved {
                        let addresses: Vec<String> =
                            nearby.addresses.iter().map(ToString::to_string).collect();
                        log(format!("found {} at {}", peer.name, addresses.join(", ")));
                    }
                    hood.network
                        .found(nearby.fingerprint, nearby.addresses.clone());
                }
                hood.nearby.insert(nearby.fingerprint, nearby);
            }
            Sighting::Gone(fingerprint) => {
                hood.nearby.remove(&fingerprint);
            }
        }
    }
}

/// The next sighting; never, without discovery.
async fn next_sighting(
    sightings: &mut Option<mpsc::UnboundedReceiver<Sighting>>,
) -> Option<Sighting> {
    match sightings {
        Some(sightings) => sightings.recv().await,
        None => std::future::pending().await,
    }
}

/// Resolves when Quit is picked in the tray menu; picking Settings opens the settings window on
/// the way. Never resolves without a tray.
async fn quit_requested(tray: &mut Option<Tray>) {
    let Some(tray) = tray else {
        return std::future::pending().await;
    };
    loop {
        match tray.picked().await {
            Pick::Quit => return,
            Pick::Settings if tray.system() => open_settings_as_user(),
            Pick::Settings => open_settings(),
        }
    }
}

/// Opens the settings window as the session's signed-in user: never as the system account,
/// whose window could open files and programs with all its rights.
fn open_settings_as_user() {
    #[cfg(windows)]
    {
        use mkc_platform_windows::{security, service};
        let opened = std::env::current_exe()
            .map_err(anyhow::Error::from)
            .and_then(|executable| {
                let session = security::current_session()?;
                service::start_as_user(session, &executable, "settings")
            });
        match opened {
            Ok(window) => {
                std::thread::spawn(move || {
                    let _ = window.wait(Duration::MAX);
                });
            }
            Err(err) => log(format!("could not open the settings window: {err:#}")),
        }
    }
}

/// Opens the settings window, in a process of its own.
fn open_settings() {
    let spawned = std::env::current_exe().and_then(|executable| {
        let mut command = std::process::Command::new(executable);
        command
            .arg("settings")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // No console, and no ties to the agent.
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        command.spawn()
    });
    match spawned {
        // Waiting on the window keeps it from lingering as a zombie once it closes.
        Ok(mut window) => {
            std::thread::spawn(move || {
                let _ = window.wait();
            });
        }
        Err(err) => log(format!("could not open the settings window: {err}")),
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

/// What a network event means to the engine. Notices and pairing events mean nothing to it.
pub fn net_input(event: NetEvent) -> Option<NetInput<mkc_net::Link>> {
    Some(match event {
        NetEvent::Up(link) => NetInput::Up {
            peer: link.peer(),
            link,
        },
        NetEvent::Down { peer, id, .. } => NetInput::Down { peer, id },
        NetEvent::Message { peer, id, message } => NetInput::Message { peer, id, message },
        NetEvent::Transfer { peer, id, transfer } => NetInput::Transfer { peer, id, transfer },
        NetEvent::Notice(_) | NetEvent::Paired(_) | NetEvent::PairingFailed(_) => return None,
    })
}

//! The per-session agent: the only always-on mkc process. It runs as the signed-in user and owns
//! capture, injection, networking, the clipboard and the tray icon.
//!
//! [`run`] wires the parts together: the [`platform`] backend for this desktop, the network and
//! discovery from `mkc-net`, and the [`engine`] that decides which machine the pointer is on. The
//! CLI reaches the running agent through [`ipc`] to ask its [`status`], pair it with another
//! machine, reload its settings or stop it.

pub mod config;
pub mod engine;
pub mod files;
pub mod install;
pub mod ipc;
pub mod keys;
mod log;
mod networks;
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
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use mkc_core::layout::Edge;
use mkc_core::tray::{Pick, Tone};
use mkc_net::{
    Advert, Discovery, Fingerprint, Identity, Link, Nearby, NetEvent, Network, Paired, PairingCode,
    Sighting, Trust,
};
use mkc_proto::message::{
    CAP_CLIPBOARD, CAP_DATAGRAMS, CAP_INPUT, CAP_LAYOUT, Capability, Hello, Monitor, PROTOCOL,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::MissedTickBehavior;

use crate::config::{Config, Paths, edge_name, parse_edge, with_port};
use crate::engine::{Engine, NetInput, Pointer};
use crate::ipc::{Incoming, Request, Response};
pub use crate::log::log;
use crate::pairing::{NearbyMachine, PairState, Pairing};
use crate::status::{Status, Stopped};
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

/// Why `request` is refused to a client that is not an elevated administrator, when mkc runs
/// as a Windows service: anyone signed in may reach the service's pipe. `None` if it is not.
///
/// Whatever adds trust or shares more takes an administrator; forgetting a machine, moving
/// one and sharing less stay open to the signed-in user.
fn needs_administrator(request: &Request) -> Option<&'static str> {
    match request {
        Request::PairOpen
        | Request::PairJoin { .. }
        | Request::PairClose
        | Request::PeerAdd { .. } => Some(
            "mkc runs as a Windows service on this PC, so pairing takes an administrator: run \
             this in a terminal opened with Run as administrator",
        ),
        Request::Stop => Some(
            "mkc runs as a Windows service on this PC, which starts it again by itself; an \
             administrator can stop it with `sc stop mkc`, or remove it with \
             `mkc uninstall --system`",
        ),
        Request::ClipboardSet { share, max_mb } if *share == Some(true) || max_mb.is_some() => {
            Some(
                "mkc runs as a Windows service on this PC, so sharing the clipboard, or changing \
                 how much, takes an administrator; turning it off does not",
            )
        }
        _ => None,
    }
}

/// Why a session ended.
enum Outcome {
    Stop,
    Reload,
    /// Another user's session took the screen.
    Inactive,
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
    let mut secured = None;
    #[cfg(windows)]
    if options.system {
        anyhow::ensure!(
            mkc_platform_windows::security::running_as_system(),
            "`mkc agent --system` is what mkc's Windows service runs, as the system account; \
             `mkc install --system` sets it up"
        );
        // The installer secured the folder; this keeps it so, and refuses one made by others.
        if let Some(dir) = paths.config.parent() {
            secured = Some(mkc_platform_windows::security::secure_service_dir(dir)?);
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
    #[cfg(windows)]
    if let Some(mkc_platform_windows::security::Secured::Replaced { aside, reason }) = secured {
        log(format!(
            "the service's folder {reason}, so mkc set it aside as {} and starts afresh",
            aside.display()
        ));
    }
    // A user's own mkc, perhaps started before the service was installed by an administrator
    // who is not that user, gives way to the service's.
    #[cfg(windows)]
    if options.system
        && let Ok(session) = mkc_platform_windows::security::current_session()
        && let Some(user) = mkc_platform_windows::security::session_user_sid(session)
        && let Ok(Some(_)) = ipc::stop_user_agent(&user).await
    {
        log("asked this user's own mkc to stop, as the service's runs now");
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
        if let Some(tray) = &mut tray {
            tray.show(
                Tone::Starting,
                "mkc is starting: the desktop may be asking for permission",
            )
            .await;
        }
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
            Ok(Outcome::Inactive) => {
                log("another user's session took the screen: mkc waits until this one is back");
                let waiting = WaitingStatus {
                    paths,
                    options,
                    started,
                    reason: "another user is using this machine; mkc waits until this user is \
                             back"
                        .to_owned(),
                };
                let back = async {
                    while platform::session_in_use(options.system).await == Some(false) {
                        tokio::time::sleep(SESSION_CHECK).await;
                    }
                };
                match wait_to_retry(None, &waiting, &mut requests, &mut tray, &pairing, back).await
                {
                    Waited::Stop => break,
                    Waited::Asked | Waited::Done => {
                        pause = FIRST_PAUSE;
                        log("this user's session is back");
                    }
                }
            }
            // Nothing restarts mkc on Windows, so it tries again itself, more slowly each time;
            // but a permission the user refused is asked for again only when they say so.
            Err(err) => {
                // A session that ran a while before failing starts the pauses over.
                if began.elapsed() > Duration::from_secs(300) {
                    pause = FIRST_PAUSE;
                }
                // GNOME ends mkc's session as its screen locks or unlocks.
                let asks_permission = platform::asks_permission();
                let locked_at_failure =
                    asks_permission && platform::screen_locked().await == Some(true);
                let refused = platform::refused_by_user(&err);
                let reason = if refused {
                    "the desktop's permission for mkc to control this machine was refused"
                        .to_owned()
                } else {
                    format!("{err:#}")
                };
                if refused {
                    log(format!(
                        "mkc stopped working: {reason}. It asks again when told to: `mkc reload`, \
                         or Try again in its settings window"
                    ));
                } else {
                    log(format!(
                        "mkc stopped working: {reason}. Trying again in {} s",
                        pause.as_secs()
                    ));
                }
                let wait = (!refused).then_some(pause);
                let waiting = WaitingStatus {
                    paths,
                    options,
                    started,
                    reason: reason.clone(),
                };
                let never = std::future::pending::<()>();
                match wait_to_retry(wait, &waiting, &mut requests, &mut tray, &pairing, never).await
                {
                    Waited::Stop => break,
                    Waited::Asked => {
                        pause = FIRST_PAUSE;
                        continue;
                    }
                    Waited::Done => pause = (pause * 3).min(Duration::from_secs(300)),
                }
                // A locked screen shows no permission dialog, and GNOME loses one asked for as
                // the screen unlocks: ask once the screen has been unlocked for a moment.
                if !asks_permission {
                    continue;
                }
                if platform::screen_locked().await != Some(true) {
                    if locked_at_failure {
                        settled_unlocked().await;
                    }
                } else {
                    log("waiting until this screen is unlocked to start again");
                    let waiting = WaitingStatus {
                        paths,
                        options,
                        started,
                        reason: "the screen is locked; mkc starts again once it is unlocked"
                            .to_owned(),
                    };
                    match wait_to_retry(
                        None,
                        &waiting,
                        &mut requests,
                        &mut tray,
                        &pairing,
                        settled_unlocked(),
                    )
                    .await
                    {
                        Waited::Stop => break,
                        Waited::Asked | Waited::Done => {}
                    }
                }
            }
        }
    }
    drop(endpoint);
    Ok(())
}

/// How a wait to try again ended.
enum Waited {
    /// Asked to stop.
    Stop,
    /// Asked to try again now, as by `mkc reload`.
    Asked,
    /// The pause is over.
    Done,
}

/// What mkc reports about itself while it does not work.
struct WaitingStatus<'a> {
    paths: &'a Paths,
    options: &'a RunOptions,
    started: Instant,
    reason: String,
}

impl WaitingStatus<'_> {
    /// The status as of now, if mkc tries again at `retry` by itself.
    fn status(&self, retry: Option<Instant>, privileged: bool) -> Status {
        let config = Config::load_or_new(self.paths.config.as_path()).ok();
        let peers = config
            .iter()
            .flat_map(|config| &config.peers)
            .map(|peer| engine::PeerState {
                name: peer.name.clone(),
                fingerprint: peer.fingerprint.clone(),
                edge: peer.edge.clone(),
                connected: false,
                round_trip_ms: None,
                os: None,
                monitors: Vec::new(),
                problem: None,
            })
            .collect();
        Status {
            name: config
                .as_ref()
                .map(|config| config.name.clone())
                .unwrap_or_default(),
            version: env!("CARGO_PKG_VERSION").into(),
            fingerprint: String::new(),
            port: config
                .as_ref()
                .map_or(config::DEFAULT_PORT, |config| config.port),
            monitors: Vec::new(),
            uptime_s: self.started.elapsed().as_secs(),
            starting: false,
            pointer: Pointer::Here,
            peers,
            nearby: Vec::new(),
            clipboard: config
                .as_ref()
                .map(|config| config.clipboard.clone())
                .unwrap_or_default(),
            system: self.options.system,
            log: self
                .options
                .log_file
                .as_ref()
                .map(|file| file.display().to_string()),
            stopped: Some(Stopped {
                reason: self.reason.clone(),
                retry_in_s: retry.map(|at| {
                    at.saturating_duration_since(Instant::now())
                        .as_secs()
                        .max(1)
                }),
            }),
            problems: Vec::new(),
            receive_only: self.options.receive_only,
            release_keys: config
                .as_ref()
                .map(|config| config.release_keys.clone())
                .unwrap_or_default(),
            discovery: config.as_ref().is_none_or(|config| config.discovery),
            networks: Vec::new(),
            privileged,
            raise: settings_window::raised(),
            locked: false,
            corner: config.as_ref().map_or(0, |config| config.switching.corner),
            delay_ms: config
                .as_ref()
                .map_or(0, |config| config.switching.delay_ms),
            lock_together: config
                .as_ref()
                .is_some_and(|config| config.switching.lock_together),
            aligns: Vec::new(),
            hotkeys: config
                .as_ref()
                .map(|config| config.hotkeys.clone())
                .unwrap_or_default(),
            peer_hotkeys: Vec::new(),
        }
    }
}

/// Waits `pause` before trying again, or with `None` until asked to, still answering the CLI
/// and the settings window: `mkc reload` tries again at once.
async fn wait_to_retry(
    pause: Option<Duration>,
    waiting: &WaitingStatus<'_>,
    requests: &mut mpsc::Receiver<Incoming>,
    tray: &mut Option<Tray>,
    pairing: &Pairing,
    resume: impl Future<Output = ()>,
) -> Waited {
    tokio::pin!(resume);
    let retry = pause.map(|pause| Instant::now() + pause);
    if let Some(tray) = tray {
        let (tone, text) = status::stopped_summary(&Stopped {
            reason: waiting.reason.clone(),
            retry_in_s: pause.map(|pause| pause.as_secs()),
        });
        tray.show(tone, &text).await;
    }
    let waited = async {
        match pause {
            Some(pause) => tokio::time::sleep(pause).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(waited);
    loop {
        tokio::select! {
            () = &mut waited => return Waited::Done,
            () = &mut resume => return Waited::Done,
            Some(incoming) = requests.recv() => {
                let Incoming { request, reply, privileged } = incoming;
                if !privileged && let Some(message) = needs_administrator(&request) {
                    let _ = reply.send(Response::Error { message: message.into() });
                    continue;
                }
                let response = match request {
                    Request::Stop => {
                        let _ = reply.send(Response::Done);
                        log("stopping: `mkc stop`");
                        return Waited::Stop;
                    }
                    Request::Reload => {
                        let _ = reply.send(Response::Done);
                        log("trying again now, as asked");
                        return Waited::Asked;
                    }
                    Request::Status => {
                        Response::Status(Box::new(waiting.status(retry, privileged)))
                    }
                    Request::OpenSettings => {
                        settings_window::open(waiting.options.system);
                        Response::Done
                    }
                    Request::PairPoll => {
                        Response::Pairing(pairing.state(Instant::now()).seen_by(privileged))
                    }
                    _ => Response::Error {
                        message: format!(
                            "mkc is not working right now: {}. `mkc status` says more, and \
                             `mkc reload` tries again now",
                            waiting.reason
                        ),
                    },
                };
                let _ = reply.send(response);
            }
            TrayAction::Quit = tray_action(tray) => {
                log("stopping: Quit in the tray menu");
                return Waited::Stop;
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
    /// The networks this machine is on, as far as the system rates them.
    networks: Vec<networks::Network>,
    /// The addresses on public networks, where mkc keeps quiet.
    quiet_on: Vec<std::net::IpAddr>,
    nearby: HashMap<Fingerprint, Nearby>,
    /// Where pairings this machine joined report back.
    joined: mpsc::UnboundedSender<Joined>,
}

impl Neighbourhood {
    /// The networks this machine is on changed: mkc keeps quiet on public ones.
    fn networks_changed(&mut self, networks: Vec<networks::Network>) {
        let public: Vec<std::net::IpAddr> = networks
            .iter()
            .filter(|network| network.public)
            .flat_map(|network| network.addresses.iter().copied())
            .collect();
        if let Some(discovery) = &self.discovery
            && let Err(err) = discovery.exclude(public.clone())
        {
            log(format!("could not keep quiet on public networks: {err:#}"));
        }
        if public != self.quiet_on {
            for network in networks.iter().filter(|network| network.public) {
                log(format!(
                    "not announcing this machine on {}, a public network",
                    network.name
                ));
            }
            self.quiet_on = public;
        }
        self.networks = networks;
    }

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

/// How often mkc looks whether this user's session is the one on screen.
const SESSION_CHECK: Duration = Duration::from_secs(2);
/// How many looks in a row must find it in the background before mkc steps aside.
const SESSION_AWAY_CHECKS: u32 = 3;
/// How long a start waits on the desktop before mkc says so in its log.
const STARTUP_NOTICE: Duration = Duration::from_secs(20);
/// How long a start waits on a permission dialog before mkc gives up on it, closes it and tries
/// again: GNOME can lose a dialog it was asked for as the screen unlocked.
const STARTUP_PATIENCE: Duration = Duration::from_secs(120);
/// How long the screen must stay unlocked before mkc asks the desktop for permission again.
const UNLOCK_SETTLE: Duration = Duration::from_secs(3);

/// Returns once this user's screen has stayed unlocked for [`UNLOCK_SETTLE`].
async fn settled_unlocked() {
    let mut unlocked_since = None;
    loop {
        if platform::screen_locked().await == Some(true) {
            unlocked_since = None;
        } else {
            let since = *unlocked_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= UNLOCK_SETTLE {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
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
        let mut starting = Box::pin(platform::start(&desktop));
        let asks_permission = platform::asks_permission();
        let notice = tokio::time::sleep(STARTUP_NOTICE);
        let patience = tokio::time::sleep(STARTUP_PATIENCE);
        tokio::pin!(notice, patience);
        let mut noticed = false;
        // Err: the start ended without the desktop, with what to do next, or None when the
        // desktop never answered.
        let begun: Result<platform::Platform, Option<Outcome>> = loop {
            tokio::select! {
                platform = &mut starting => {
                    break Ok(platform.context("starting the desktop backend")?);
                }
                () = &mut notice, if !noticed => {
                    noticed = true;
                    log(format!(
                        "still waiting for the desktop after {} s: if it asks whether mkc may \
                         control this machine, choose Allow; the question may be behind other \
                         windows. `mkc reload` asks again",
                        STARTUP_NOTICE.as_secs()
                    ));
                }
                () = &mut patience, if asks_permission => break Err(None),
                Some(incoming) = requests.recv() => {
                    let status = self.status(
                        Pointer::Here,
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        true,
                        Vec::new(),
                    );
                    match self.answer(incoming, status, pairing, None) {
                        Then::Continue => {}
                        Then::End(outcome) => break Err(Some(outcome)),
                        // Nothing runs yet to apply the settings to: start again with them.
                        Then::Apply => break Err(Some(Outcome::Reload)),
                    }
                }
                TrayAction::Quit = tray_action(tray) => {
                    log("stopping: Quit in the tray menu");
                    return Ok(Outcome::Stop);
                }
            }
        };
        let platform = match begun {
            Ok(platform) => platform,
            Err(ended) => {
                // The dialogs of a start given up on would outlive it, and the next start's
                // would stack on them.
                drop(starting);
                platform::abandon_start().await;
                return match ended {
                    Some(outcome) => Ok(outcome),
                    None => Err(anyhow!(
                        "the desktop did not answer mkc's request for permission within {} s",
                        STARTUP_PATIENCE.as_secs()
                    )),
                };
            }
        };
        // Copied files travel as bundles; the backends know only their paths.
        let platform::Platform {
            commands,
            mut events,
            monitors,
            done,
        } = files::adapt(platform, self.options.system);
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
        let mut here = monitors.clone();

        let hello = Hello {
            protocol: PROTOCOL,
            name: config.name.clone(),
            os: std::env::consts::OS.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            capabilities: vec![
                Capability::new(CAP_INPUT, 0),
                Capability::new(CAP_CLIPBOARD, 1),
                Capability::new(CAP_DATAGRAMS, 0),
                Capability::new(CAP_LAYOUT, 0),
                Capability::new(mkc_proto::message::CAP_LOCK, 0),
                // Marks this run, so a peer replaces the link of a run that ended at once.
                Capability::new(
                    &format!("{}{:016x}", mkc_net::SESSION_PREFIX, session_id()),
                    0,
                ),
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
                network.keep_dialing(peer.fingerprint, Some(with_port(address)));
            } else if let Some(seen) = entry.seen_at.as_deref().and_then(|seen| seen.parse().ok()) {
                // Where it was last reached, until discovery finds it, or where discovery
                // cannot look.
                network.found(peer.fingerprint, vec![seen]);
            }
        }
        let advert = Advert {
            fingerprint: self.identity.fingerprint(),
            name: config.name.clone(),
            os: std::env::consts::OS.into(),
            port: config.port,
            pairing: false,
        };
        let (discovery, mut sightings) = if !config.discovery {
            log("not looking for mkc on the network: discovery is off in the settings");
            (None, None)
        } else {
            match Discovery::start(advert) {
                Ok((discovery, sightings)) => (Some(discovery), Some(sightings)),
                Err(err) => {
                    log(format!("not looking for mkc on the network: {err:#}"));
                    (None, None)
                }
            }
        };
        let mut networks = networks::watch();
        let (joined, mut joins) = mpsc::unbounded_channel();
        let mut hood = Neighbourhood {
            network,
            discovery,
            networks: Vec::new(),
            quiet_on: Vec::new(),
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
        engine.set_identity(self.identity.fingerprint());
        engine.set_switching(switching(&config));
        engine.set_monitors(here.clone());
        engine.set_hotkeys(hotkeys(&config));
        engine.set_clipboard(config.clipboard.settings());
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut session_check = tokio::time::interval(SESSION_CHECK);
        session_check.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // Seconds this user's session has been in the background, to let a brief switch pass.
        let mut away_checks = 0u32;
        // Whether this screen was locked at the last look, to tell peers when it locks.
        let mut was_locked = platform::screen_locked().await.unwrap_or(false);
        let stopping = stop_signal();
        tokio::pin!(stopping);
        let mut shown = None;
        let mut shown_locked = false;
        let outcome = loop {
            if engine.locked() != shown_locked {
                shown_locked = engine.locked();
                if let Some(tray) = tray {
                    tray.set_locked(shown_locked).await;
                }
            }
            let release = status::keys_in_words(&self.config().release_keys);
            let summary = status::summary(&engine.pointer(), &engine.peer_states(), &release);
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
                    Some(NetEvent::Rejected { peer }) => engine.peer_problem(
                        peer,
                        "it no longer trusts this machine: it forgot it, or was paired again \
                         elsewhere. Pair the two again, or forget it here"
                            .into(),
                    ),
                    Some(event) => {
                        if let NetEvent::Up(link) = &event {
                            self.remember_address(link);
                        }
                        if let NetEvent::Down { peer, reason, .. } = &event
                            && reason.contains("no longer paired")
                        {
                            engine.peer_problem(
                                *peer,
                                "it forgot this machine. Pair the two again, or forget it here"
                                    .into(),
                            );
                        }
                        if let Some(input) = net_input(event) {
                            engine.on_net(input, Instant::now());
                        }
                    }
                    None => break Ok(Outcome::Stop),
                },
                event = events.recv() => match event {
                    Some(event) => {
                        if let platform::Event::Monitors(monitors) = &event {
                            here.clone_from(monitors);
                        }
                        engine.on_platform(event, Instant::now());
                    }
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
                _ = session_check.tick() => {
                    let locked = platform::screen_locked().await.unwrap_or(false);
                    if locked && !was_locked {
                        engine.screen_locked();
                    }
                    was_locked = locked;
                    if platform::session_in_use(self.options.system).await == Some(false) {
                        away_checks += 1;
                        if away_checks >= SESSION_AWAY_CHECKS {
                            break Ok(Outcome::Inactive);
                        }
                    } else {
                        away_checks = 0;
                    }
                }
                Some(found) = networks.recv() => hood.networks_changed(found),
                Some(joined) = joins.recv() => {
                    if self.joined(joined, pairing)
                        && !self.apply_settings(&mut engine, &mut hood, &trust, capturing)
                    {
                        break Ok(Outcome::Reload);
                    }
                }
                Some(incoming) = requests.recv() => {
                    let mut status = self.status(
                        engine.pointer(),
                        engine.peer_states(),
                        hood.machines(&self.config()),
                        here.clone(),
                        false,
                        engine.limitations(),
                    );
                    status.networks.clone_from(&hood.networks);
                    status.locked = engine.locked();
                    if let Some(response) = self.answer_engine(&incoming.request, &mut engine) {
                        let _ = incoming.reply.send(response);
                        continue;
                    }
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
                action = tray_action(tray) => match action {
                    TrayAction::Quit => {
                        log("stopping: Quit in the tray menu");
                        break Ok(Outcome::Stop);
                    }
                    TrayAction::ToggleLock => engine.set_locked(!engine.locked()),
                },
                () = &mut stopping => {
                    log("stopping");
                    break Ok(Outcome::Stop);
                }
            }
            for note in engine.take_notes() {
                log(note);
            }
            // A peer's screen locked: this one locks too, if its user wants that.
            if engine.take_lock_asked() && self.config().switching.lock_together && !was_locked {
                log("locking this screen, as a paired machine locked its own");
                if let Err(err) = platform::lock_screen().await {
                    log(format!("could not lock the screen: {err:#}"));
                }
            }
            // A peer's user moved this machine there: move that peer here to match.
            let placements = engine.take_placements();
            if !placements.is_empty() {
                let (_, then) = self.edit_settings(
                    "moved peers to match where their users placed this machine",
                    |config| {
                        for placed in &placements {
                            let name = config
                                .peer_with(&placed.peer)
                                .map(|peer| peer.name.clone())
                                .context("a placement from a peer that is not paired")?;
                            config.move_peer_since(&name, placed.edge, placed.since)?;
                        }
                        Ok(())
                    },
                );
                if matches!(then, Then::Apply)
                    && !self.apply_settings(&mut engine, &mut hood, &trust, capturing)
                {
                    break Ok(Outcome::Reload);
                }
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
        problems: Vec<String>,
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
                    problem: None,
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
            stopped: None,
            problems,
            receive_only: self.options.receive_only,
            release_keys: config.release_keys.clone(),
            discovery: config.discovery,
            networks: Vec::new(),
            privileged: true,
            raise: settings_window::raised(),
            locked: false,
            corner: config.switching.corner,
            delay_ms: config.switching.delay_ms,
            lock_together: config.switching.lock_together,
            aligns: config
                .peers
                .iter()
                .map(|peer| (peer.name.clone(), peer.align))
                .collect(),
            hotkeys: config.hotkeys.clone(),
            peer_hotkeys: config
                .peers
                .iter()
                .map(|peer| (peer.name.clone(), peer.hotkey.clone()))
                .collect(),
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
        if !privileged && let Some(message) = needs_administrator(&request) {
            let _ = reply.send(Response::Error {
                message: message.into(),
            });
            return Then::Continue;
        }
        let (response, outcome) = match (request, hood) {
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
            (Request::PeerAlign { name, align }, _) => {
                let done = format!("lining {name}'s screen up by its {align}");
                self.edit_settings(&done, |config| {
                    let align: config::Align =
                        serde_json::from_value(serde_json::Value::String(align.clone())).map_err(
                            |_| anyhow!("{align:?} is not one of stretch, start, center or end"),
                        )?;
                    let peer = config
                        .peers
                        .iter_mut()
                        .find(|peer| peer.name.eq_ignore_ascii_case(&name))
                        .with_context(|| format!("no paired machine is named {name}"))?;
                    peer.align = align;
                    Ok(())
                })
            }
            (Request::Hotkey { target, keys }, _) => {
                let done = format!("set the hotkey for {target}");
                self.edit_settings(&done, |config| {
                    config::usages(&keys)?;
                    match target.as_str() {
                        "lock" => config.hotkeys.lock = keys,
                        "next" => config.hotkeys.next = keys,
                        name => {
                            let peer = config
                                .peers
                                .iter_mut()
                                .find(|peer| peer.name.eq_ignore_ascii_case(name))
                                .with_context(|| {
                                    format!("{name} is neither lock, next nor a paired machine")
                                })?;
                            peer.hotkey = keys;
                        }
                    }
                    config.validate()
                })
            }
            (Request::OpenSettings, _) => {
                settings_window::open(self.options.system);
                (Response::Done, Then::Continue)
            }
            (Request::Status, _) => (
                Response::Status(Box::new(Status {
                    privileged,
                    ..status
                })),
                Then::Continue,
            ),
            // The answer says whether the file can be applied, which the CLI's user wants to know.
            (Request::Reload, _) => match Config::load_or_new(self.config_path)
                .and_then(|config| config.validate().map(|()| config))
            {
                Ok(_) => (Response::Done, Then::Apply),
                Err(err) => (
                    Response::Error {
                        message: format!("{err:#}; mkc keeps the settings in use"),
                    },
                    Then::Continue,
                ),
            },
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
                    let found = config
                        .peers
                        .iter()
                        .find(|peer| peer.name.eq_ignore_ascii_case(&name))
                        .map(|peer| peer.name.clone());
                    let Some(found) = found else {
                        let names: Vec<&str> =
                            config.peers.iter().map(|peer| peer.name.as_str()).collect();
                        bail!(
                            "no paired machine is named {name}; the paired ones are: {}",
                            if names.is_empty() {
                                "none".to_owned()
                            } else {
                                names.join(", ")
                            }
                        );
                    };
                    config.remove_peer(&found);
                    Ok(())
                })
            }
            (
                Request::PeerAdd {
                    name,
                    fingerprint,
                    edge,
                    address,
                },
                _,
            ) => {
                let done = format!("trusting {name}, beyond the {edge} edge");
                self.edit_settings(&done, |config| {
                    config.set_peer(config::PeerEntry {
                        name: name.clone(),
                        fingerprint: fingerprint.trim().to_owned(),
                        edge: edge_name(parse_edge(&edge)?).to_owned(),
                        address: address.as_deref().map(with_port),
                        placed: 0,
                        seen_at: None,
                        align: Default::default(),
                        hotkey: Vec::new(),
                    })
                })
            }
            (
                Request::SettingsSet {
                    name,
                    release_keys,
                    discovery,
                    corner,
                    delay_ms,
                    lock_together,
                },
                _,
            ) => self.edit_settings("changed this machine's settings", |config| {
                if let Some(corner) = corner {
                    config.switching.corner = corner;
                }
                if let Some(delay_ms) = delay_ms {
                    config.switching.delay_ms = delay_ms;
                }
                if let Some(lock_together) = lock_together {
                    config.switching.lock_together = lock_together;
                }
                if let Some(name) = name {
                    let name = name.trim();
                    ensure!(!name.is_empty(), "a machine needs a name");
                    config.name = name.to_owned();
                }
                if let Some(keys) = release_keys {
                    config.release_keys = keys;
                }
                if let Some(discovery) = discovery {
                    config.discovery = discovery;
                }
                config.validate()?;
                config.release_keys().map(|_| ())
            }),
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
            (Request::Lock { .. } | Request::SwitchTo { .. }, _) => (
                Response::Error {
                    message: STILL_STARTING.into(),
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

    /// Applies `new` to the running session where it can: peers coming, going or moving to
    /// another edge, the clipboard settings, the release keys and the name. False when the port
    /// or discovery changed, which take a new network, or when a machine without capture now
    /// needs it, which takes a new session and on GNOME the user's consent.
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
        if new.port != old.port || new.discovery != old.discovery {
            return Ok(false);
        }
        // Paired machines keep the name they gave this one; machines nearby see the new one.
        if new.name != old.name
            && let Some(discovery) = &hood.discovery
            && let Err(err) = discovery.set_name(&new.name)
        {
            log(format!("could not announce the new name: {err:#}"));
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
                .keep_dialing(peer.fingerprint, entry.address.as_deref().map(with_port));
            if let Some(nearby) = hood.nearby.get(&peer.fingerprint) {
                hood.network
                    .found(peer.fingerprint, nearby.addresses.clone());
            }
        }
        let old_peers = old.engine_peers()?;
        let moved: Vec<Fingerprint> = peers
            .iter()
            .filter(|peer| {
                old_peers.iter().any(|before| {
                    before.fingerprint == peer.fingerprint
                        && (before.edge != peer.edge || before.since != peer.since)
                })
            })
            .map(|peer| peer.fingerprint)
            .collect();
        engine.set_peers(peers, Instant::now());
        // Each moved peer hears where it now sits, so its own layout follows.
        for peer in &moved {
            engine.send_placement(peer);
        }
        engine.set_clipboard(new.clipboard.settings());
        engine.set_release_keys(new.release_keys()?);
        engine.set_switching(switching(&new));
        engine.set_hotkeys(hotkeys(&new));
        *self.settings.borrow_mut() = new;
        Ok(true)
    }

    /// Answers the requests that act on the running engine, or `None` for the others.
    fn answer_engine(&self, request: &Request, engine: &mut Engine<Link>) -> Option<Response> {
        match request {
            Request::Lock { on } => {
                engine.set_locked(on.unwrap_or(!engine.locked()));
                Some(Response::Done)
            }
            Request::SwitchTo { name } => Some(if engine.switch_to(name, Instant::now()) {
                Response::Done
            } else {
                Response::Error {
                    message: format!(
                        "the pointer cannot go to {name} now: it is not paired, not connected, \
                         or the pointer is on another machine"
                    ),
                }
            }),
            _ => None,
        }
    }

    /// Notes where a peer was reached, so it is found there next time without discovery.
    fn remember_address(&self, link: &Link) {
        let address = link.remote_address().to_string();
        let known = self
            .config()
            .peer_with(&link.peer())
            .is_some_and(|peer| peer.address.is_some() || peer.seen_at.as_ref() == Some(&address));
        if known {
            return;
        }
        let saved = Config::load_or_new(self.config_path).and_then(|mut config| {
            let peer = link.peer();
            if let Some(entry) = config.peers.iter_mut().find(|entry| {
                entry
                    .fingerprint
                    .parse::<Fingerprint>()
                    .is_ok_and(|key| key == peer)
            }) {
                entry.seen_at = Some(address.clone());
            }
            config.save(self.config_path)?;
            Ok(config)
        });
        match saved {
            Ok(config) => *self.settings.borrow_mut() = config,
            Err(err) => log(format!("could not note where a peer was reached: {err:#}")),
        }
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
/// What the tray's menu asks of the running session.
enum TrayAction {
    Quit,
    ToggleLock,
}

/// The next pick in the tray's menu that the session acts on; the settings window opens here.
async fn tray_action(tray: &mut Option<Tray>) -> TrayAction {
    let Some(tray) = tray else {
        return std::future::pending().await;
    };
    loop {
        match tray.picked().await {
            Pick::Quit => return TrayAction::Quit,
            Pick::ToggleLock => return TrayAction::ToggleLock,
            Pick::Settings => settings_window::open(tray.system()),
        }
    }
}

/// The engine's hotkeys, from the settings file's; keys that are not keys are left out, as the
/// file's check reports them.
fn hotkeys(config: &Config) -> Vec<(engine::Hotkey, Vec<mkc_proto::HidUsage>)> {
    let keys = |codes: &[String]| config::usages(codes).unwrap_or_default();
    let mut hotkeys = vec![
        (engine::Hotkey::Lock, keys(&config.hotkeys.lock)),
        (engine::Hotkey::Next, keys(&config.hotkeys.next)),
    ];
    for peer in &config.peers {
        if let Ok(fingerprint) = peer.fingerprint.parse() {
            hotkeys.push((engine::Hotkey::To(fingerprint), keys(&peer.hotkey)));
        }
    }
    hotkeys
}

/// The engine's switching settings, from the settings file's.
fn switching(config: &Config) -> engine::Switching {
    engine::Switching {
        corner: config.switching.corner,
        delay: Duration::from_millis(u64::from(config.switching.delay_ms)),
    }
}

/// The one settings window: opened as the signed-in user, or brought forward when open.
mod settings_window {
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    #[cfg(windows)]
    use std::time::Duration;

    use crate::log;

    /// Whether a window mkc opened is still open.
    static OPEN: AtomicBool = AtomicBool::new(false);
    /// How often the window was asked to come forward.
    static RAISED: AtomicU64 = AtomicU64::new(0);

    /// How often the open window was asked to come forward, for it to notice.
    pub fn raised() -> u64 {
        RAISED.load(Ordering::Relaxed)
    }

    /// Opens the settings window, or brings the open one forward. `system` is mkc run by its
    /// service, whose window opens as the session's signed-in user: never as the system account,
    /// whose window could open files and programs with all its rights.
    pub fn open(system: bool) {
        if OPEN.load(Ordering::Relaxed) {
            RAISED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let opened = if system { open_as_user() } else { open_here() };
        if let Err(err) = opened {
            log(format!("could not open the settings window: {err:#}"));
        }
    }

    /// Marks the window open until `wait` returns, on a thread of its own.
    fn watch(wait: impl FnOnce() + Send + 'static) {
        OPEN.store(true, Ordering::Relaxed);
        std::thread::spawn(move || {
            wait();
            OPEN.store(false, Ordering::Relaxed);
        });
    }

    #[cfg(windows)]
    fn open_as_user() -> anyhow::Result<()> {
        use mkc_platform_windows::{security, service};
        let executable = std::env::current_exe()?;
        let session = security::current_session()?;
        let window = service::start_as_user(session, &executable, "settings --window")?;
        watch(move || {
            let _ = window.wait(Duration::MAX);
        });
        Ok(())
    }

    #[cfg(not(windows))]
    fn open_as_user() -> anyhow::Result<()> {
        open_here()
    }

    /// Opens the window in a process of its own, as this process's user.
    fn open_here() -> anyhow::Result<()> {
        let executable = std::env::current_exe()?;
        let mut command = std::process::Command::new(executable);
        command
            .args(["settings", "--window"])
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
        let mut window = command.spawn()?;
        // Waiting on the window keeps it from lingering as a zombie once it closes.
        watch(move || {
            let _ = window.wait();
        });
        Ok(())
    }
}

/// A number marking this run of mkc, the same for all its sessions.
fn session_id() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    static ID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *ID.get_or_init(|| {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        hasher.finish()
    })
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
        NetEvent::Notice(_)
        | NetEvent::Paired(_)
        | NetEvent::PairingFailed(_)
        | NetEvent::Rejected { .. } => return None,
    })
}

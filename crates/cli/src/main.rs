//! `mkc`: one self-contained executable per OS and CPU, holding the agent and the CLI, and in
//! time the settings window.

#[cfg(any(target_os = "linux", windows))]
mod spike;

use std::future::Future;
use std::io::{self, Write};
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use mkc_agent::RunOptions;
use mkc_agent::config::{Config, Paths, PeerEntry, edge_name, parse_edge, with_port};
use mkc_agent::ipc::{self, Request, Response};
use mkc_agent::pairing::{NearbyMachine, PairState};
use mkc_core::layout::Edge;
use mkc_core::probe::Report;
use mkc_net::PairingCode;

/// How to get going, shown under `mkc --help`.
const QUICK_START: &str = "\
Getting started, on each machine:
  1. mkc install          start mkc now and at every sign-in
  2. mkc pair             on one machine: shows a code
     mkc pair CODE        on the other: type that code, and say where its screen is
Then move the pointer past that edge of the screen. `mkc settings` opens the settings window,
and `mkc status` says what mkc is doing and anything that does not work.";

#[derive(Parser)]
#[command(
    name = "mkc",
    bin_name = "mkc",
    version,
    about = "Share one mouse, keyboard and clipboard between Windows and Linux machines",
    after_help = QUICK_START
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start mkc now and at every sign-in: for this user, or with --system as a Windows service
    Install {
        /// For this user, at each of their sign-ins, with no administrator rights: the default
        #[arg(long, conflicts_with = "system")]
        user: bool,
        /// On Windows, as a service, from the sign-in screen on, which also reaches the lock
        /// screen and admin prompts; takes an administrator
        #[arg(long)]
        system: bool,
        /// Only be controlled from other machines: this machine's own mouse and keyboard never
        /// move to another (on GNOME this also skips the input-capture question)
        #[arg(long, conflicts_with = "system")]
        receive_only: bool,
    },
    /// Pair with another machine on this network: one shows a code, and the other types it
    Pair {
        /// The code the other machine shows. Without it, this machine shows a code to type there
        code: Option<String>,
        /// Where the other machine's screen is, seen from this one; asked if left out
        #[arg(long, value_enum)]
        edge: Option<EdgeArg>,
        /// The machine to pair with, by name, when several show a code
        #[arg(long, value_name = "NAME")]
        with: Option<String>,
        /// Where to reach the other machine if it does not show up by itself: a host or IP
        /// address, with :port if not 24802
        #[arg(long)]
        address: Option<String>,
    },
    /// Show what mkc is doing, and anything that does not work
    Status,
    /// Open the settings window: the screens' layout, the paired machines, pairing
    Settings {
        /// Open the window in this process, rather than asking the running mkc to
        #[arg(long, hide = true)]
        window: bool,
    },
    /// Show or change how this machine shares the clipboard: text, formatted text and images
    Clipboard {
        /// Share the clipboard (on) or keep it on this machine (off); left out, nothing changes
        #[arg(value_enum, value_name = "on|off")]
        sharing: Option<Switch>,
        /// The largest copy, in MB, this machine sends or fetches
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=64))]
        max_mb: Option<u32>,
    },
    /// List the paired machines, move one to another edge, forget one, or trust one by its key
    #[command(subcommand, visible_alias = "machine")]
    Peer(PeerCommand),
    /// Keep the pointer on this machine (on), let it cross again (off), or switch between the two
    Lock {
        /// on or off; left out, it switches
        #[arg(value_enum, value_name = "on|off")]
        keep: Option<Switch>,
    },
    /// Send the pointer to a paired machine at once, without crossing an edge
    Switch {
        /// The machine's name, as `mkc peer list` shows it
        name: String,
    },
    /// Change how the pointer crosses: corners kept from crossing, a push needed first, and
    /// locking screens together
    Switching {
        /// Pixels at each end of an edge that never cross, so corners stay reachable; 0 for none
        #[arg(long, value_parser = clap::value_parser!(u32).range(0..=500))]
        corner: Option<u32>,
        /// Milliseconds the pointer must push against an edge before it crosses; 0 for at once
        #[arg(long, value_parser = clap::value_parser!(u32).range(0..=2000))]
        delay: Option<u32>,
        /// Lock this machine's screen when a paired machine locks its own (on or off)
        #[arg(long, value_enum, value_name = "on|off")]
        lock_together: Option<Switch>,
    },
    /// Set a hotkey, which acts wherever the keyboard's focus is: `lock` keeps the pointer here,
    /// `next` sends it to the next machine, and a machine's name sends it there
    Hotkey {
        /// lock, next, or a paired machine's name
        target: String,
        /// The keys held together, as W3C key codes such as ControlLeft ShiftLeft F12; none
        /// clears the hotkey
        keys: Vec<String>,
    },
    /// Rename this machine, as the other machines see it
    Rename {
        /// The new name
        name: String,
    },
    /// Start mkc in the background, after a Quit or `mkc stop`
    Start {
        /// Run by the autostart entry at sign-in: first hand the session's display to systemd
        #[arg(long, hide = true)]
        session: bool,
    },
    /// Stop mkc until the next sign-in or `mkc start`
    Stop,
    /// Have the running mkc read its settings again, or try again now after a problem
    Reload,
    /// Show where mkc's log is, and its latest lines
    Log {
        /// How many of the latest lines to show
        #[arg(long, default_value_t = 30)]
        lines: usize,
    },
    /// Run mkc in this terminal until Ctrl+C, rather than in the background
    Run {
        /// Only be controlled from other machines: never capture input here
        #[arg(long)]
        receive_only: bool,
    },
    /// Stop starting mkc at sign-in, keeping its settings and this machine's key
    Uninstall {
        /// For this user: the default
        #[arg(long, conflicts_with = "system")]
        user: bool,
        /// The Windows service; takes an administrator
        #[arg(long)]
        system: bool,
    },
    /// Print this machine's name and key, for pairing by hand
    Id,
    /// Report what this desktop offers mkc, for finding out why something does not work
    Probe {
        /// Print the report as JSON
        #[arg(long)]
        json: bool,
    },
    /// What `mkc install` starts in the background, logging to a file
    #[command(hide = true)]
    Agent {
        /// Only receive input: never capture it here
        #[arg(long)]
        receive_only: bool,
        /// Run as the system account, as mkc's Windows service starts it
        #[arg(long, hide = true)]
        system: bool,
    },
    /// What mkc's Windows service runs; only Windows starts it
    #[command(hide = true)]
    Service,
    /// What the service's agent starts as the signed-in user, to reach their clipboard
    #[command(hide = true)]
    ClipboardHelper,
    /// Hands-on experiments with this desktop's input and clipboard interfaces
    #[cfg(any(target_os = "linux", windows))]
    #[command(subcommand, hide = true)]
    Spike(spike::Spike),
}

#[derive(Subcommand)]
enum PeerCommand {
    /// List the paired machines, where each sits and whether it is connected
    List,
    /// Move a paired machine beyond another edge of this machine's screen; one already there
    /// takes its old place
    Move {
        /// The machine's name, as `mkc peer list` shows it
        name: String,
        /// The edge of this machine's screen it sits beyond
        #[arg(long, value_enum)]
        edge: EdgeArg,
    },
    /// Line a paired machine's screen up with this one's where their sizes differ
    Align {
        /// The machine's name, as `mkc peer list` shows it
        name: String,
        /// stretch: each end meets each end; start: the top or left ends meet; center: the
        /// middles; end: the bottom or right ends
        #[arg(long, value_enum)]
        to: AlignArg,
    },
    /// Forget a paired machine: it can no longer connect, until paired again
    #[command(visible_alias = "forget")]
    Remove {
        /// The machine's name, as `mkc peer list` shows it
        name: String,
    },
    /// Trust a machine by its key, as `mkc id` prints it there, without a pairing code
    Add {
        /// A name for the machine
        name: String,
        /// The machine's key, as `mkc id` prints it there
        #[arg(long)]
        fingerprint: String,
        /// The edge of this machine's screen it sits beyond
        #[arg(long, value_enum)]
        edge: EdgeArg,
        /// Where to reach it: a host or IP address, with :port if not 24802. Leave it out on one
        /// side, and that side waits for the other to connect
        #[arg(long)]
        address: Option<String>,
    },
}

/// On or off, as a command-line value.
#[derive(Clone, Copy, ValueEnum)]
pub enum Switch {
    On,
    Off,
}

/// How screens line up, as a command-line value.
#[derive(Clone, Copy, ValueEnum)]
pub enum AlignArg {
    Stretch,
    Start,
    Center,
    End,
}

/// A desktop edge, as a command-line value.
#[derive(Clone, Copy, ValueEnum)]
pub enum EdgeArg {
    Left,
    Right,
    Top,
    Bottom,
}

impl From<EdgeArg> for Edge {
    fn from(edge: EdgeArg) -> Self {
        match edge {
            EdgeArg::Left => Edge::Left,
            EdgeArg::Right => Edge::Right,
            EdgeArg::Top => Edge::Top,
            EdgeArg::Bottom => Edge::Bottom,
        }
    }
}

fn main() {
    let result = match Cli::parse().command {
        Some(command) => dispatch(command),
        None => bare(),
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            // One line, as people read it: the causes follow the error, each after a colon.
            eprintln!("Error: {err:#}");
            std::process::exit(1);
        }
    }
}

/// `mkc` with no command: double-clicked, it opens the settings window; in a terminal, it says
/// how to get going.
fn bare() -> Result<i32> {
    #[cfg(windows)]
    if mkc_platform_windows::console::started_outside_a_terminal() {
        mkc_platform_windows::console::leave_own_console();
        mkc_ui::run()?;
        return Ok(0);
    }
    use clap::CommandFactory;
    Cli::command().print_help()?;
    Ok(0)
}

/// Runs `command`, and returns the exit code: 0 when all is well.
fn dispatch(command: Command) -> Result<i32> {
    match command {
        Command::Probe { json } => {
            let report = probe()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "mkc {} probe ({} {})\n",
                    env!("CARGO_PKG_VERSION"),
                    std::env::consts::OS,
                    std::env::consts::ARCH
                );
                print!("{report}");
            }
        }
        Command::Id => id()?,
        Command::Pair {
            code,
            edge,
            with,
            address,
        } => match code {
            None => show_code()?,
            Some(code) => join(&code, edge.map(Edge::from), with, address)?,
        },
        Command::Peer(command) => peer(command)?,
        Command::Rename { name } => rename(&name)?,
        Command::Hotkey { target, keys } => {
            mkc_agent::config::usages(&keys)?;
            let request = Request::Hotkey {
                target: target.clone(),
                keys: keys.clone(),
            };
            match block_on(ipc::ask(&request))?? {
                Some(response) => expect_done(response)?,
                None => edit_settings_file(|config| {
                    match target.as_str() {
                        "lock" => config.hotkeys.lock = keys.clone(),
                        "next" => config.hotkeys.next = keys.clone(),
                        name => {
                            let found = peer_name(config, name)?;
                            if let Some(peer) =
                                config.peers.iter_mut().find(|peer| peer.name == found)
                            {
                                peer.hotkey = keys.clone();
                            }
                        }
                    }
                    config.validate()
                })?,
            }
            if keys.is_empty() {
                println!("The hotkey for {target} is cleared.");
            } else {
                println!(
                    "{} now works for {target}, wherever the keyboard's focus is.",
                    mkc_agent::status::keys_in_words(&keys)
                );
                if cfg!(target_os = "linux") {
                    println!(
                        "GNOME and KDE ask once to allow mkc's shortcuts. Sway and other wlroots \
                         compositors have no global shortcuts for apps: bind keys to `mkc lock` \
                         or `mkc switch NAME` in their own configuration instead."
                    );
                }
            }
        }
        Command::Lock { keep } => {
            let on = keep.map(|keep| matches!(keep, Switch::On));
            expect_done(ask(&Request::Lock { on })?)?;
            let locked = match ask(&Request::Status)? {
                Response::Status(status) => status.locked,
                _ => on.unwrap_or(false),
            };
            if locked {
                println!("The pointer stays on this machine. `mkc lock off` lets it cross again.");
            } else {
                println!("The pointer crosses to the other machines again.");
            }
        }
        Command::Switch { name } => {
            expect_done(ask(&Request::SwitchTo { name: name.clone() })?)?;
            println!("The pointer is on {name}.");
        }
        Command::Switching {
            corner,
            delay,
            lock_together,
        } => switching(
            corner,
            delay,
            lock_together.map(|on| matches!(on, Switch::On)),
        )?,
        Command::Run { receive_only } => run(receive_only, false, false)?,
        Command::Agent {
            receive_only,
            system,
        } => run(receive_only, true, system)?,
        Command::Service => service()?,
        Command::ClipboardHelper => clipboard_helper()?,
        Command::Status => return status(),
        Command::Clipboard { sharing, max_mb } => {
            clipboard(sharing.map(|switch| matches!(switch, Switch::On)), max_mb)?;
        }
        Command::Settings { window } => settings(window)?,
        Command::Start { session } => start(session)?,
        Command::Stop => stop()?,
        Command::Reload => return reload_command(),
        Command::Log { lines } => log(lines)?,
        Command::Install {
            user: _,
            system,
            receive_only,
        } => install(system, receive_only)?,
        Command::Uninstall { user: _, system } => uninstall(system)?,
        #[cfg(any(target_os = "linux", windows))]
        Command::Spike(spike) => spike::run(spike)?,
    }
    Ok(0)
}

fn id() -> Result<()> {
    // The running mkc knows; the service's key file is for administrators only.
    let (name, fingerprint) = match block_on(ipc::ask(&Request::Status))?? {
        Some(Response::Status(status)) => (status.name, status.fingerprint),
        _ => {
            let paths = Paths::current()?;
            let identity = if Paths::system().is_ok_and(|system| system.key == paths.key) {
                mkc_agent::keys::load_or_create_for_machine(&paths.key)?
            } else {
                mkc_agent::keys::load_or_create(&paths.key)?
            };
            let config = Config::load_or_new(&paths.config)?;
            (config.name, identity.fingerprint().to_string())
        }
    };
    println!("This machine: {name}");
    println!("Key:          {fingerprint}");
    let address = local_address().unwrap_or_else(|| "ADDRESS".into());
    println!(
        "\nTo pair, run `mkc pair` on one machine and type the code it shows on the other, with \
         `mkc pair CODE`."
    );
    println!(
        "\nTo pair by hand instead, each machine trusts the other's key. On the other machine,\n\
         with EDGE the edge of its screen that leads here (left, right, top or bottom), run:\n"
    );
    println!(
        "  mkc peer add {} --fingerprint {fingerprint} --edge EDGE --address {address}",
        shell_word(&name)
    );
    println!("\nThen do the same the other way: `mkc id` there, and `mkc peer add …` here.");
    Ok(())
}

/// The address other machines on the network most likely reach this one by. Connecting a UDP
/// socket sends nothing; it only picks the interface that routes outward.
fn local_address() -> Option<String> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

fn shell_word(word: &str) -> String {
    if word
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    {
        word.to_owned()
    } else {
        format!("\"{}\"", word.replace('"', "\\\""))
    }
}

/// The paired machines: through the running mkc, which also says who is connected and works
/// for anyone signed in when mkc runs as a Windows service, or else from the settings file.
fn peer(command: PeerCommand) -> Result<()> {
    let running = matches!(
        block_on(ipc::ask(&Request::Status))??,
        Some(Response::Status(_))
    );
    match command {
        PeerCommand::List => list_peers(),
        PeerCommand::Move { name, edge } => {
            let edge = edge_name(Edge::from(edge)).to_owned();
            if running {
                expect_done(ask(&Request::PeerSetEdge {
                    name: name.clone(),
                    edge: edge.clone(),
                })?)?;
            } else {
                edit_settings_file(|config| {
                    let found = peer_name(config, &name)?;
                    config.move_peer(&found, parse_edge(&edge)?)
                })?;
            }
            println!("{name} now sits beyond the {edge} edge of this screen.");
            println!("{name} follows by itself, once both machines run this version of mkc.");
            Ok(())
        }
        PeerCommand::Align { name, to } => {
            let align = match to {
                AlignArg::Stretch => "stretch",
                AlignArg::Start => "start",
                AlignArg::Center => "center",
                AlignArg::End => "end",
            };
            if running {
                expect_done(ask(&Request::PeerAlign {
                    name: name.clone(),
                    align: align.to_owned(),
                })?)?;
            } else {
                edit_settings_file(|config| {
                    let found = peer_name(config, &name)?;
                    if let Some(peer) = config.peers.iter_mut().find(|peer| peer.name == found) {
                        peer.align =
                            serde_json::from_value(serde_json::Value::String(align.to_owned()))?;
                    }
                    Ok(())
                })?;
            }
            println!("{name}'s screen now lines up with this one by its {align}.");
            Ok(())
        }
        PeerCommand::Remove { name } => {
            if running {
                expect_done(ask(&Request::PeerRemove { name: name.clone() })?)?;
            } else {
                edit_settings_file(|config| {
                    let found = peer_name(config, &name)?;
                    config.remove_peer(&found);
                    Ok(())
                })?;
            }
            println!("{name} is forgotten: it can no longer connect to this machine.");
            println!(
                "Forget this machine on {name} too (`mkc peer remove`, or Forget in its settings \
                 window), or it keeps trying to connect."
            );
            Ok(())
        }
        PeerCommand::Add {
            name,
            fingerprint,
            edge,
            address,
        } => {
            let edge = edge_name(Edge::from(edge)).to_owned();
            if running {
                expect_done(ask(&Request::PeerAdd {
                    name: name.clone(),
                    fingerprint: fingerprint.clone(),
                    edge: edge.clone(),
                    address: address.clone(),
                })?)?;
            } else {
                edit_settings_file(|config| {
                    config.set_peer(PeerEntry {
                        name: name.clone(),
                        fingerprint: fingerprint.trim().to_owned(),
                        edge: edge.clone(),
                        address: address.as_deref().map(with_port),
                        placed: 0,
                        seen_at: None,
                        align: Default::default(),
                        hotkey: Vec::new(),
                    })
                })?;
            }
            println!("{name} is now trusted, beyond the {edge} edge of this screen.");
            println!("It connects once it trusts this machine too: `mkc id` here says how.");
            Ok(())
        }
    }
}

/// The paired machine named `name`, ignoring case.
fn peer_name(config: &Config, name: &str) -> Result<String> {
    if let Some(peer) = config
        .peers
        .iter()
        .find(|peer| peer.name.eq_ignore_ascii_case(name))
    {
        return Ok(peer.name.clone());
    }
    let names: Vec<&str> = config.peers.iter().map(|peer| peer.name.as_str()).collect();
    if names.is_empty() {
        bail!("no machine is paired yet");
    }
    bail!(
        "no paired machine is named {name}; the paired ones are: {}",
        names.join(", ")
    )
}

/// Changes the settings file of a mkc that is not running.
fn edit_settings_file(change: impl FnOnce(&mut Config) -> Result<()>) -> Result<()> {
    let paths = Paths::current()?;
    let mut config = Config::load_or_new(&paths.config)?;
    change(&mut config)?;
    config.save(&paths.config)
}

fn list_peers() -> Result<()> {
    let (peers, settings) = match block_on(ipc::ask(&Request::Status))?? {
        Some(Response::Status(status)) => (
            status
                .peers
                .into_iter()
                .map(|peer| {
                    let state = match (peer.connected, peer.round_trip_ms) {
                        (true, Some(ms)) => format!("connected, {ms:.1} ms"),
                        (true, None) => "connected".to_owned(),
                        (false, _) => "not connected".to_owned(),
                    };
                    (peer.name, peer.edge, state, peer.fingerprint)
                })
                .collect::<Vec<_>>(),
            None,
        ),
        _ => {
            let paths = Paths::current()?;
            let config = Config::load_or_new(&paths.config)?;
            let peers = config
                .peers
                .into_iter()
                .map(|peer| {
                    let state = match peer.address {
                        Some(address) => format!("mkc not running; reached at {address}"),
                        None => "mkc not running".to_owned(),
                    };
                    (peer.name, peer.edge, state, peer.fingerprint)
                })
                .collect();
            (peers, Some(paths.config))
        }
    };
    if peers.is_empty() {
        println!("No machine is paired yet: `mkc pair` pairs one.");
    } else {
        let width = |pick: fn(&(String, String, String, String)) -> usize, title: &str| {
            peers.iter().map(pick).max().unwrap_or(0).max(title.len())
        };
        let name_width = width(|peer| peer.0.chars().count(), "MACHINE");
        let edge_width = width(|peer| peer.1.len(), "EDGE");
        let state_width = width(|peer| peer.2.len(), "STATE");
        println!(
            "{:<name_width$}  {:<edge_width$}  {:<state_width$}  KEY",
            "MACHINE", "EDGE", "STATE"
        );
        for (name, edge, state, key) in &peers {
            println!("{name:<name_width$}  {edge:<edge_width$}  {state:<state_width$}  {key}");
        }
    }
    if let Some(settings) = settings {
        println!("Settings: {}", settings.display());
    }
    Ok(())
}

/// Changes how the pointer crosses, and says how it crosses now.
fn switching(corner: Option<u32>, delay: Option<u32>, lock_together: Option<bool>) -> Result<()> {
    if corner.is_some() || delay.is_some() || lock_together.is_some() {
        let request = Request::SettingsSet {
            name: None,
            release_keys: None,
            discovery: None,
            corner,
            delay_ms: delay,
            lock_together,
        };
        match block_on(ipc::ask(&request))?? {
            Some(response) => expect_done(response)?,
            None => edit_settings_file(|config| {
                if let Some(corner) = corner {
                    config.switching.corner = corner;
                }
                if let Some(delay) = delay {
                    config.switching.delay_ms = delay;
                }
                if let Some(lock_together) = lock_together {
                    config.switching.lock_together = lock_together;
                }
                config.validate()
            })?,
        }
    }
    let switching = match block_on(ipc::ask(&Request::Status))?? {
        Some(Response::Status(status)) => mkc_agent::config::SwitchingConfig {
            corner: status.corner,
            delay_ms: status.delay_ms,
            lock_together: status.lock_together,
        },
        _ => Config::load_or_new(&Paths::current()?.config)?.switching,
    };
    match switching.corner {
        0 => println!("Every part of an edge crosses, corners too."),
        pixels => println!("{pixels} pixels at each end of an edge never cross."),
    }
    match switching.delay_ms {
        0 => println!("The pointer crosses as soon as it meets an edge."),
        ms => println!("The pointer crosses after pushing against an edge for {ms} ms."),
    }
    if switching.lock_together {
        println!("This machine locks its screen when a paired machine locks its own.");
    }
    Ok(())
}

/// Renames this machine, as its peers see it.
fn rename(name: &str) -> Result<()> {
    let request = Request::SettingsSet {
        name: Some(name.to_owned()),
        release_keys: None,
        discovery: None,
        corner: None,
        delay_ms: None,
        lock_together: None,
    };
    match block_on(ipc::ask(&request))?? {
        Some(response) => expect_done(response)?,
        None => edit_settings_file(|config| {
            config.name = name.trim().to_owned();
            config.validate()
        })?,
    }
    println!("This machine is now called {}.", name.trim());
    Ok(())
}

/// An answer that should be `Done`.
fn expect_done(response: Response) -> Result<()> {
    match response {
        Response::Done => Ok(()),
        Response::Error { message } => bail!("{message}"),
        _ => bail!("{UNEXPECTED}"),
    }
}

/// What to say when the running mkc answers something this one does not expect.
const UNEXPECTED: &str = "the running mkc answered something this one does not understand: it \
                          may be another version. `mkc status` shows its version; `mkc stop` and \
                          `mkc start` run this one";

/// Runs the agent: in this terminal, or in the background with its log in a file. `system` is
/// the agent mkc's Windows service starts, as the system account.
fn run(receive_only: bool, background: bool, system: bool) -> Result<()> {
    let paths = if system {
        Paths::system()?
    } else {
        Paths::locate()?
    };
    #[cfg(windows)]
    if background {
        mkc_platform_windows::console::leave_own_console();
    }
    let options = RunOptions {
        receive_only,
        log_file: background.then(|| paths.log.clone()),
        system,
    };
    if cfg!(windows) && !background {
        mkc_agent::log(
            "if Windows asks whether mkc may use the network, allow it on private networks",
        );
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the runtime")?
        .block_on(mkc_agent::run(&paths, &options))
}

/// Runs a short task on a runtime of its own.
fn block_on<F: Future>(future: F) -> Result<F::Output> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("starting the runtime")?
        .block_on(future))
}

/// What to say when mkc is not running, depending on whether it is set up to start.
fn not_running() -> String {
    if mkc_agent::install::is_installed() {
        "mkc is not running. `mkc start` starts it.".to_owned()
    } else {
        "mkc is not set up on this machine yet: `mkc install` starts it now and at every \
         sign-in, or `mkc run` runs it in this terminal."
            .to_owned()
    }
}

/// Exit code: mkc is not running, as systemd's own status says.
const NOT_RUNNING_CODE: i32 = 3;

fn status() -> Result<i32> {
    match block_on(ipc::ask(&Request::Status))?? {
        Some(Response::Status(status)) => {
            print!("{status}");
            if !status.version.is_empty() && status.version != env!("CARGO_PKG_VERSION") {
                println!(
                    "Note:     this command is mkc {}, and the running mkc is {}: `mkc stop` and \
                     `mkc start` run the newer one",
                    env!("CARGO_PKG_VERSION"),
                    status.version
                );
            }
            Ok(i32::from(status.stopped.is_some()))
        }
        Some(Response::Error { message }) => bail!("{message}"),
        Some(_) => bail!("{UNEXPECTED}"),
        None => {
            println!("{}", not_running());
            if let Some(log) = log_path() {
                println!("Its log is {}.", log.display());
            }
            Ok(NOT_RUNNING_CODE)
        }
    }
}

/// Where the log of the mkc that runs, or would run, here is.
fn log_path() -> Option<std::path::PathBuf> {
    let paths = Paths::current().ok()?;
    #[cfg(windows)]
    if mkc_platform_windows::service::installed() {
        return Some(paths.log);
    }
    paths.log.exists().then_some(paths.log)
}

/// Shows where the log is, and its last `lines` lines.
fn log(lines: usize) -> Result<()> {
    let path = match block_on(ipc::ask(&Request::Status))?? {
        Some(Response::Status(status)) => status.log.map(std::path::PathBuf::from),
        _ => None,
    }
    .or_else(log_path);
    let Some(path) = path else {
        println!(
            "mkc writes no log here: it runs in a terminal, which shows what it says, or has not \
             run in the background yet."
        );
        return Ok(());
    };
    println!("mkc's log: {}", path.display());
    if cfg!(target_os = "linux") {
        println!("Its service's own messages: journalctl --user -u mkc -e");
    }
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let all: Vec<&str> = text.lines().collect();
            println!();
            for line in &all[all.len().saturating_sub(lines)..] {
                println!("{line}");
            }
        }
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => println!(
            "Only administrators may read it, as mkc runs as a Windows service: run this in a \
             terminal opened with Run as administrator."
        ),
        Err(err) => println!("It cannot be read: {err}"),
    }
    Ok(())
}

/// Opens the settings window: the running mkc opens it as the signed-in user, or brings the
/// open one forward; without a running mkc, this process does.
fn settings(here: bool) -> Result<()> {
    if !here && let Some(Response::Done) = block_on(ipc::ask(&Request::OpenSettings))?? {
        return Ok(());
    }
    mkc_ui::run()
}

fn start(session: bool) -> Result<()> {
    if block_on(mkc_agent::install::start_user_from(session))?? {
        println!("mkc is running. See what it is doing with `mkc status`.");
    } else {
        println!("mkc is already running.");
    }
    Ok(())
}

/// Asks the running agent, which must be running.
fn ask(request: &Request) -> Result<Response> {
    match block_on(ipc::ask(request))?? {
        Some(Response::Error { message }) => bail!("{message}"),
        Some(response) => Ok(response),
        None => bail!("{}", not_running()),
    }
}

/// Shows a pairing code and waits until a machine pairs with it.
fn show_code() -> Result<()> {
    let Response::PairOpened { code, seconds } = ask(&Request::PairOpen)? else {
        bail!("{UNEXPECTED}");
    };
    let digits: String = code.chars().filter(char::is_ascii_digit).collect();
    println!("Pairing code: {code}\n");
    println!("On the other machine, run:\n\n    mkc pair {digits}\n");
    println!(
        "The code works once, within {} minutes. Waiting… (Ctrl+C stops)",
        seconds / 60
    );
    block_on(async {
        let interrupted = tokio::signal::ctrl_c();
        tokio::pin!(interrupted);
        loop {
            tokio::select! {
                _ = &mut interrupted => {
                    let _ = ipc::ask(&Request::PairClose).await;
                    println!("Stopped pairing; the code no longer works.");
                    return Ok(());
                }
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            match ipc::ask(&Request::PairPoll).await? {
                Some(Response::Pairing(PairState::Waiting { .. })) => {}
                Some(Response::Pairing(PairState::Paired { name, os, edge })) => {
                    println!(
                        "Paired with {name} ({}), beyond the {edge} edge of this screen.",
                        mkc_agent::status::os_name(&os)
                    );
                    println!(
                        "Move the pointer past that edge to use {name}. `mkc settings` or \
                         `mkc peer move` puts it elsewhere."
                    );
                    return Ok(());
                }
                Some(Response::Pairing(PairState::Failed { reason })) => {
                    bail!("pairing failed: {reason}. Run `mkc pair` again for a new code.")
                }
                Some(Response::Pairing(PairState::Expired)) => {
                    bail!("the code expired. Run `mkc pair` again for a new one.")
                }
                Some(Response::Pairing(PairState::Idle)) => bail!("pairing was stopped"),
                Some(_) => bail!("{UNEXPECTED}"),
                None => bail!("mkc stopped"),
            }
        }
    })?
}

/// Pairs with the machine that shows `code`.
fn join(
    code: &str,
    edge: Option<Edge>,
    with: Option<String>,
    address: Option<String>,
) -> Result<()> {
    let code: PairingCode = code.parse()?;
    let machine = match &address {
        Some(_) => None,
        None => Some(showing_a_code(with.as_deref())?),
    };
    let who = machine
        .as_ref()
        .map_or_else(|| "that machine".to_owned(), |machine| machine.name.clone());
    let edge = match edge {
        Some(edge) => edge,
        None => ask_edge(&who)?,
    };
    println!("Pairing with {who}…");
    let request = Request::PairJoin {
        fingerprint: machine.map(|machine| machine.fingerprint),
        address,
        code: code.digits().to_owned(),
        edge: edge_name(edge).to_owned(),
    };
    match ask(&request) {
        Ok(Response::Pairing(PairState::Paired { name, os, edge })) => {
            println!(
                "Paired with {name} ({}), beyond the {edge} edge of this screen. The two \
                 connect in a moment.",
                mkc_agent::status::os_name(&os)
            );
            println!(
                "Move the pointer past that edge to use {name}. `mkc settings` or `mkc peer \
                 move` puts it elsewhere."
            );
            if cfg!(target_os = "linux") {
                println!(
                    "If this desktop asks whether mkc may capture input, choose Allow: it lets \
                     the pointer cross to {name}."
                );
            }
            Ok(())
        }
        Ok(_) => bail!("{UNEXPECTED}"),
        Err(err) if format!("{err:#}").contains(mkc_net::UNREACHABLE) => bail!(
            "{err:#}.\nA firewall there may block mkc. Try the other way round: run `mkc pair` \
             here, and type the code it shows on {who}."
        ),
        Err(err) => Err(err),
    }
}

/// The one machine nearby that shows a pairing code, named `with` if given. Discovery may need
/// a moment after mkc starts, so this looks for a few seconds.
fn showing_a_code(with: Option<&str>) -> Result<NearbyMachine> {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let Response::Nearby { machines } = ask(&Request::Nearby)? else {
            bail!("{UNEXPECTED}");
        };
        let mut showing: Vec<NearbyMachine> = machines
            .into_iter()
            .filter(|machine| machine.pairing)
            .filter(|machine| with.is_none_or(|name| machine.name.eq_ignore_ascii_case(name)))
            .collect();
        match showing.len() {
            1 => return Ok(showing.remove(0)),
            0 if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(500)),
            0 => bail!(
                "no machine on this network shows a pairing code{}. Run `mkc pair` on the other \
                 machine first, then type its code here. If it shows one already, this network \
                 may hide it: give its address with --address.",
                with.map(|name| format!(" as {name}")).unwrap_or_default()
            ),
            _ => {
                let names: Vec<&str> = showing
                    .iter()
                    .map(|machine| machine.name.as_str())
                    .collect();
                bail!(
                    "several machines show a pairing code: {}. Choose one with --with NAME.",
                    names.join(", ")
                )
            }
        }
    }
}

/// Asks where `who`'s screen is, seen from this one.
fn ask_edge(who: &str) -> Result<Edge> {
    loop {
        print!("Where is {who}'s screen, seen from this one? (left, right, top or bottom): ");
        io::stdout().flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            bail!("no edge given; say it with --edge");
        }
        let edge = match line.trim().to_ascii_lowercase().as_str() {
            "left" | "l" => Edge::Left,
            "right" | "r" => Edge::Right,
            "top" | "t" | "up" | "above" => Edge::Top,
            "bottom" | "b" | "down" | "below" => Edge::Bottom,
            _ => {
                println!("Please type left, right, top or bottom.");
                continue;
            }
        };
        return Ok(edge);
    }
}

/// What mkc's Windows service runs.
fn service() -> Result<()> {
    #[cfg(windows)]
    return mkc_agent::service::run();
    #[cfg(not(windows))]
    bail!("only Windows has mkc's service")
}

/// Serves the clipboard to the agent of mkc's service over standard input and output, which carry
/// nothing else.
fn clipboard_helper() -> Result<()> {
    #[cfg(windows)]
    return mkc_platform_windows::clipboard_helper::serve(std::io::stdin(), std::io::stdout());
    #[cfg(not(windows))]
    bail!("only Windows needs mkc's clipboard helper")
}

/// Changes the clipboard settings, through the running agent when there is one, and shows them.
fn clipboard(share: Option<bool>, max_mb: Option<u32>) -> Result<()> {
    let paths = Paths::current()?;
    if share.is_some() || max_mb.is_some() {
        match block_on(ipc::ask(&Request::ClipboardSet { share, max_mb }))?? {
            Some(Response::Error { message }) => bail!("{message}"),
            Some(_) => {}
            None => {
                let mut config = Config::load_or_new(&paths.config)?;
                if let Some(share) = share {
                    config.clipboard.share = share;
                }
                if let Some(max_mb) = max_mb {
                    config.clipboard.max_mb = max_mb;
                }
                config.save(&paths.config)?;
            }
        }
    }
    // The running mkc says; the service's settings file is for administrators only.
    let settings = match block_on(ipc::ask(&Request::Status))?? {
        Some(Response::Status(status)) => status.clipboard,
        _ => Config::load_or_new(&paths.config)?.clipboard,
    };
    if settings.share {
        println!(
            "The clipboard is shared with the peers: text, formatted text and images, copies \
             up to {} MB.",
            settings.max_mb
        );
        println!(
            "A copy moves only when it is pasted on another machine. Copies an app marks as \
             secret, as password managers do, stay here."
        );
    } else {
        println!("The clipboard stays on this machine: `mkc clipboard on` shares it.");
    }
    Ok(())
}

fn stop() -> Result<()> {
    match block_on(ipc::ask(&Request::Stop))?? {
        Some(Response::Done) => {
            println!("mkc is stopping. `mkc start` starts it again; it also starts at sign-in.");
        }
        Some(Response::Error { message }) => bail!("{message}"),
        Some(_) => bail!("{UNEXPECTED}"),
        None => println!("mkc is not running."),
    }
    Ok(())
}

/// `mkc reload`: applies the settings file again, or tries again now after a problem.
fn reload_command() -> Result<i32> {
    match block_on(ipc::ask(&Request::Reload))?? {
        Some(Response::Done) => {
            println!(
                "The running mkc read its settings again, or tries again if it was stuck. \
                 `mkc status` shows how it goes."
            );
            Ok(0)
        }
        Some(Response::Error { message }) => bail!("{message}"),
        Some(_) => bail!("{UNEXPECTED}"),
        None => {
            println!("{}", not_running());
            Ok(NOT_RUNNING_CODE)
        }
    }
}

fn install(system: bool, receive_only: bool) -> Result<()> {
    if system {
        let installed = block_on(mkc_agent::install::install_system())??;
        println!("Installed {}.", installed.executable.display());
        println!(
            "mkc now runs as a Windows service: it starts before anyone signs in, and also works \
             at the lock screen and admin prompts. It is running now."
        );
        println!(
            "It took over this user's settings and key, so paired machines still trust this PC. \
             Pairing now takes an administrator: `mkc pair` in a terminal opened with Run as \
             administrator, or Pair as administrator in the settings window."
        );
        println!(
            "Windows lets other machines reach it on networks it calls private. On a public \
             network it lets nothing in: in Windows' Settings, under Network, make the network \
             private."
        );
        for note in installed.notes {
            println!("{note}");
        }
        println!("Next: `mkc status` shows what it is doing.");
        return Ok(());
    }
    let installed = block_on(mkc_agent::install::install_user(receive_only))??;
    println!("Installed {}.", installed.executable.display());
    println!("mkc starts at every sign-in, and is starting now.");
    for note in installed.notes {
        println!("{note}");
    }
    if cfg!(windows) {
        println!(
            "Its icon is in the notification area. If Windows asks whether mkc may use the \
             network, allow it on private networks."
        );
        println!("Open a new terminal to have `mkc` on PATH.");
    } else {
        println!(
            "If this desktop asks whether mkc may control this machine, choose Allow; the \
             question may be behind other windows."
        );
        if let Some(dir) = installed.executable.parent()
            && !std::env::var_os("PATH")
                .is_some_and(|path| std::env::split_paths(&path).any(|entry| entry == dir))
        {
            println!(
                "{} is not on PATH in this terminal: sign out and in again, or run {} meanwhile.",
                dir.display(),
                installed.executable.display()
            );
        }
    }
    println!(
        "Next: `mkc pair` on this machine or the other one, to pair them; `mkc settings` opens \
         the settings window."
    );
    Ok(())
}

fn uninstall(system: bool) -> Result<()> {
    // Started from Windows' installed apps rather than a terminal: the service's removal asks
    // for an administrator itself, and what was done stays on screen a moment.
    #[cfg(windows)]
    if mkc_platform_windows::console::started_outside_a_terminal() {
        if system && !mkc_platform_windows::security::is_elevated() {
            let executable = std::env::current_exe().context("finding mkc's own program")?;
            return mkc_platform_windows::security::run_elevated(&executable, "uninstall --system");
        }
        let result = uninstall_here(system);
        if let Err(err) = &result {
            eprintln!("Error: {err:#}");
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
        if result.is_err() {
            std::process::exit(1);
        }
        return Ok(());
    }
    uninstall_here(system)
}

fn uninstall_here(system: bool) -> Result<()> {
    if system {
        let removed = block_on(mkc_agent::install::uninstall_system())??;
        if removed.is_empty() {
            println!("mkc's service was not installed.");
        }
        for item in removed {
            println!("Removed {item}.");
        }
        println!(
            "The service's settings and key stay in %ProgramData%\\mkc, for a later install. \
             Machines paired while the service ran trust that key: `mkc install --user` runs \
             mkc for this user again, with this user's own key, so pair them again."
        );
        return Ok(());
    }
    #[cfg(windows)]
    if mkc_platform_windows::service::installed() {
        bail!(
            "mkc runs as a Windows service on this PC: `mkc uninstall --system`, in a terminal \
             opened with Run as administrator, removes it"
        );
    }
    let removed = block_on(mkc_agent::install::uninstall_user())??;
    if removed.is_empty() {
        println!("mkc was not installed for this user.");
    }
    for item in removed {
        let item = item.replace("the running agent", "the running mkc, which stopped");
        println!("Removed {item}.");
    }
    if let Ok(paths) = Paths::locate() {
        println!(
            "Kept the settings, {}, and this machine's key, {}, for a later install; delete \
             them to remove mkc completely.",
            paths.config.display(),
            paths.key.display()
        );
    }
    println!(
        "The machines paired with this one still trust its key: forget it on them too \
         (`mkc peer remove`) if it goes for good."
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn probe() -> Result<Report> {
    Ok(mkc_platform_linux::probe()?)
}

#[cfg(windows)]
fn probe() -> Result<Report> {
    Ok(mkc_platform_windows::probe())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn probe() -> Result<Report> {
    anyhow::bail!("mkc runs on Linux and Windows only")
}

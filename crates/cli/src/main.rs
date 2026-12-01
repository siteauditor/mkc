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
use mkc_agent::config::{Config, Paths, PeerEntry, edge_name, with_port};
use mkc_agent::ipc::{self, Request, Response};
use mkc_agent::pairing::{NearbyMachine, PairState};
use mkc_core::layout::Edge;
use mkc_core::probe::Report;
use mkc_net::PairingCode;

/// Share one mouse, keyboard and clipboard across Windows and Linux machines.
#[derive(Parser)]
#[command(name = "mkc", bin_name = "mkc", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Report what this machine offers for input capture, injection and clipboard sharing
    Probe {
        /// Print the report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Print this machine's key fingerprint, which its peers need to trust it
    Id,
    /// Pair with another machine on this network: one shows a code, and the other types it
    Pair {
        /// The code the other machine shows. Without it, this machine shows a code to type there
        code: Option<String>,
        /// Where the other machine's screen is, seen from this one; asked if left out
        #[arg(long, value_enum)]
        edge: Option<EdgeArg>,
        /// The machine to pair with, by name, when several show a code
        #[arg(long)]
        with: Option<String>,
        /// Where to reach the other machine if it does not show up by itself: a host or IP
        /// address, with :port if not 24802
        #[arg(long)]
        address: Option<String>,
    },
    /// Trust peers by hand, and say which edge of this machine's desktop leads to each
    #[command(subcommand)]
    Peer(PeerCommand),
    /// Share this machine's mouse, keyboard and clipboard with its peers, in this terminal, until
    /// Ctrl+C
    Run {
        /// Only receive input: never capture it here, which on GNOME also skips the capture
        /// consent dialog
        #[arg(long)]
        receive_only: bool,
    },
    /// Run in the background, logging to a file: what `install --user` starts at sign-in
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
    /// Show what the running mkc is doing
    Status,
    /// Show or change how this machine shares the clipboard: text, formatted text and images
    Clipboard {
        /// Share the clipboard (on) or keep it on this machine (off); left out, nothing changes
        #[arg(value_enum)]
        sharing: Option<Switch>,
        /// The largest copy, in MB, this machine sends or fetches: from 1 to 64
        #[arg(long)]
        max_mb: Option<u32>,
    },
    /// Open the settings window: the screens' layout, the paired machines, pairing
    Settings,
    /// Start mkc in the background as `install --user` set it up, after a Quit or `mkc stop`
    Start {
        /// Run by the autostart entry at sign-in: first hand the session's display to systemd
        #[arg(long, hide = true)]
        session: bool,
    },
    /// Stop the running mkc
    Stop,
    /// Start mkc in the background from now on, and start it now
    Install {
        /// For this user, at each of their sign-ins, with no administrator rights
        #[arg(long, conflicts_with = "system")]
        user: bool,
        /// On Windows, as a service, from the sign-in screen on, which also reaches the lock
        /// screen and admin prompts; takes an administrator
        #[arg(long)]
        system: bool,
        /// Only receive input on this machine: never capture it here
        #[arg(long, conflicts_with = "system")]
        receive_only: bool,
    },
    /// Undo `install`, keeping the settings and this machine's key
    Uninstall {
        /// For this user
        #[arg(long, conflicts_with = "system")]
        user: bool,
        /// The Windows service; takes an administrator
        #[arg(long)]
        system: bool,
    },
    /// Hands-on experiments with this desktop's input and clipboard interfaces
    #[cfg(any(target_os = "linux", windows))]
    #[command(subcommand)]
    Spike(spike::Spike),
}

#[derive(Subcommand)]
enum PeerCommand {
    /// Trust a peer's key and place it beyond an edge of this machine's desktop
    Add {
        /// A name for the peer
        name: String,
        /// The peer's fingerprint, as `mkc id` prints it there
        #[arg(long)]
        fingerprint: String,
        /// The edge of this machine's desktop the peer sits beyond
        #[arg(long, value_enum)]
        edge: EdgeArg,
        /// Where to reach the peer: a host or IP address, with :port if not 24802. Leave it out
        /// on one side, and that side waits for the other to connect
        #[arg(long)]
        address: Option<String>,
    },
    /// Forget a peer
    Remove { name: String },
    /// List the peers, and where the settings live
    List,
}

/// On or off, as a command-line value.
#[derive(Clone, Copy, ValueEnum)]
pub enum Switch {
    On,
    Off,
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

fn main() -> Result<()> {
    match Cli::parse().command {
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
        Command::Run { receive_only } => run(receive_only, false, false)?,
        Command::Agent {
            receive_only,
            system,
        } => run(receive_only, true, system)?,
        Command::Service => service()?,
        Command::Status => status()?,
        Command::Clipboard { sharing, max_mb } => {
            clipboard(sharing.map(|switch| matches!(switch, Switch::On)), max_mb)?;
        }
        Command::Settings => mkc_ui::run()?,
        Command::Start { session } => start(session)?,
        Command::Stop => stop()?,
        Command::Install {
            user,
            system,
            receive_only,
        } => install(user, system, receive_only)?,
        Command::Uninstall { user, system } => uninstall(user, system)?,
        #[cfg(any(target_os = "linux", windows))]
        Command::Spike(spike) => spike::run(spike)?,
    }
    Ok(())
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
        "\nOr pair by hand: run this on the OTHER machine, not this one, with EDGE replaced by the \
         edge of that machine's desktop that leads here (left, right, top or bottom):"
    );
    println!(
        "  mkc peer add {} --fingerprint {fingerprint} --edge EDGE --address {address}",
        shell_word(&name)
    );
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

fn peer(command: PeerCommand) -> Result<()> {
    let paths = Paths::current()?;
    let mut config = Config::load_or_new(&paths.config)?;
    match command {
        PeerCommand::Add {
            name,
            fingerprint,
            edge,
            address,
        } => {
            let edge = Edge::from(edge);
            config.set_peer(PeerEntry {
                name: name.clone(),
                fingerprint: fingerprint.trim().to_owned(),
                edge: edge_name(edge).to_owned(),
                address: address.as_deref().map(with_port),
            })?;
            config.save(&paths.config)?;
            println!(
                "{name} is now trusted, beyond the {} edge.",
                edge_name(edge)
            );
            reload()?;
        }
        PeerCommand::Remove { name } => {
            if !config.remove_peer(&name) {
                bail!("no peer is named {name}");
            }
            config.save(&paths.config)?;
            println!("{name} is no longer trusted.");
            reload()?;
        }
        PeerCommand::List => {
            println!("Settings: {}", paths.config.display());
            println!("This machine: {}, UDP port {}", config.name, config.port);
            if config.peers.is_empty() {
                println!("No peers yet; add one with `mkc peer add`.");
            }
            for peer in &config.peers {
                println!(
                    "  {:<12} {:<6} {:<22} {}",
                    peer.name,
                    peer.edge,
                    peer.address.as_deref().unwrap_or("(waits for it)"),
                    peer.fingerprint
                );
            }
        }
    }
    Ok(())
}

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

const NOT_RUNNING: &str = "mkc is not running. Start it with `mkc start`, once `mkc install \
                           --user` has set it up; or run it in a terminal with `mkc run`.";

fn status() -> Result<()> {
    match block_on(ipc::ask(&Request::Status))?? {
        Some(Response::Status(status)) => print!("{status}"),
        Some(Response::Error { message }) => bail!("the agent answered: {message}"),
        Some(other) => bail!("the agent answered {other:?}"),
        None => println!("{NOT_RUNNING}"),
    }
    Ok(())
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
        None => bail!("{NOT_RUNNING}"),
    }
}

/// Shows a pairing code and waits until a machine pairs with it.
fn show_code() -> Result<()> {
    let Response::PairOpened { code, seconds } = ask(&Request::PairOpen)? else {
        bail!("the agent did not open pairing");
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
                    println!("Paired with {name} ({os}), beyond the {edge} edge of this screen.");
                    return Ok(());
                }
                Some(Response::Pairing(PairState::Failed { reason })) => {
                    bail!("pairing failed: {reason}. Run `mkc pair` again for a new code.")
                }
                Some(Response::Pairing(PairState::Expired)) => {
                    bail!("the code expired. Run `mkc pair` again for a new one.")
                }
                Some(Response::Pairing(PairState::Idle)) => bail!("pairing was stopped"),
                Some(other) => bail!("the agent answered {other:?}"),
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
                "Paired with {name} ({os}), beyond the {edge} edge of this screen. The two \
                 connect in a moment."
            );
            Ok(())
        }
        Ok(other) => bail!("the agent answered {other:?}"),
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
            bail!("the agent did not list nearby machines");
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
        Some(_) => println!("mkc is stopping."),
        None => println!("mkc is not running."),
    }
    Ok(())
}

/// Asks a running agent to read its settings again.
fn reload() -> Result<()> {
    match block_on(ipc::ask(&Request::Reload))?? {
        Some(Response::Done) => println!("The running mkc is reloading its settings."),
        Some(other) => bail!("the agent answered {other:?}"),
        None => println!("{NOT_RUNNING}"),
    }
    Ok(())
}

fn install(user: bool, system: bool, receive_only: bool) -> Result<()> {
    if system {
        let installed = block_on(mkc_agent::install::install_system())??;
        println!("Installed {}.", installed.executable.display());
        println!(
            "mkc now runs through {}, from the sign-in screen on, and is running now.",
            installed.autostart
        );
        println!(
            "It took over this user's settings and key, so paired machines still trust this PC. \
             Changing whom it trusts, as `mkc pair` does, now takes an administrator."
        );
        println!(
            "The firewall lets it in on private networks. See what it is doing with `mkc status`."
        );
        return Ok(());
    }
    if !user {
        bail!(
            "say which: `mkc install --user` for this user, with no administrator rights, or on \
             Windows `mkc install --system` as an administrator"
        );
    }
    let installed = block_on(mkc_agent::install::install_user(receive_only))??;
    println!("Installed {}.", installed.executable.display());
    println!(
        "mkc starts at every sign-in through {}, and is starting now.",
        installed.autostart
    );
    if cfg!(windows) {
        println!(
            "Its icon is in the notification area. Open a new terminal to have `mkc` on PATH."
        );
    }
    println!("See what it is doing with `mkc status`.");
    Ok(())
}

fn uninstall(user: bool, system: bool) -> Result<()> {
    if system {
        let removed = block_on(mkc_agent::install::uninstall_system())??;
        if removed.is_empty() {
            println!("mkc's service was not installed.");
        }
        for item in removed {
            println!("Removed {item}.");
        }
        println!(
            "The service's settings and key stay in %ProgramData%\\mkc. `mkc install --user` \
             runs mkc for this user again."
        );
        return Ok(());
    }
    if !user {
        bail!("say which: `mkc uninstall --user`, or on Windows `mkc uninstall --system`");
    }
    let removed = block_on(mkc_agent::install::uninstall_user())??;
    if removed.is_empty() {
        println!("mkc was not installed for this user.");
    }
    for item in removed {
        println!("Removed {item}.");
    }
    println!("The settings and this machine's key stay, for a later install.");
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

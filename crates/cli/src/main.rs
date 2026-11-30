//! `mkc`: one self-contained executable per OS and CPU, holding the agent and the CLI, and in
//! time the settings window.

#[cfg(any(target_os = "linux", windows))]
mod spike;

use std::net::UdpSocket;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use mkc_agent::RunOptions;
use mkc_agent::config::{Config, Paths, PeerEntry, edge_name, with_port};
use mkc_core::layout::Edge;
use mkc_core::probe::Report;
use mkc_net::Identity;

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
    /// Pair with peers and say which edge of this machine's desktop leads to each
    #[command(subcommand)]
    Peer(PeerCommand),
    /// Share this machine's mouse, keyboard and clipboard with its peers until Ctrl+C
    Run {
        /// Only receive input: never capture it here, which on GNOME also skips the capture
        /// consent dialog
        #[arg(long)]
        receive_only: bool,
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
        Command::Peer(command) => peer(command)?,
        Command::Run { receive_only } => run(RunOptions { receive_only })?,
        #[cfg(any(target_os = "linux", windows))]
        Command::Spike(spike) => spike::run(spike)?,
    }
    Ok(())
}

fn id() -> Result<()> {
    let paths = Paths::locate()?;
    let identity = Identity::load_or_create(&paths.key)?;
    let config = Config::load_or_new(&paths.config)?;
    let fingerprint = identity.fingerprint();
    println!("This machine: {}", config.name);
    println!("Key:          {fingerprint}");
    let address = local_address().unwrap_or_else(|| "ADDRESS".into());
    println!(
        "\nTo pair, run this on the OTHER machine, not this one, with EDGE replaced by the edge \
         of that machine's desktop that leads here (left, right, top or bottom):"
    );
    println!(
        "  mkc peer add {} --fingerprint {fingerprint} --edge EDGE --address {address}",
        shell_word(&config.name)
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
    let paths = Paths::locate()?;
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
                "{name} is now trusted, beyond the {} edge. Restart `mkc run` to connect.",
                edge_name(edge)
            );
        }
        PeerCommand::Remove { name } => {
            if !config.remove_peer(&name) {
                bail!("no peer is named {name}");
            }
            config.save(&paths.config)?;
            println!("{name} is no longer trusted.");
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

fn run(options: RunOptions) -> Result<()> {
    let paths = Paths::locate()?;
    let identity = Identity::load_or_create(&paths.key)?;
    let config = Config::load_or_new(&paths.config)?;
    if cfg!(windows) {
        mkc_agent::log(
            "if Windows asks whether mkc may use the network, allow it on private networks",
        );
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the runtime")?
        .block_on(mkc_agent::run(config, identity, options))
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

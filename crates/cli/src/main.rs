//! `mkc`: one self-contained executable per OS and CPU. It will hold the agent, the CLI and the
//! settings window; so far it offers `mkc probe` and the `mkc spike` experiments.

#[cfg(any(target_os = "linux", windows))]
mod spike;

use anyhow::Result;
use clap::{Parser, Subcommand};
use mkc_core::probe::Report;

/// Share one mouse, keyboard and clipboard across Windows and Linux machines.
#[derive(Parser)]
#[command(name = "mkc", version, about)]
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
    /// Hands-on experiments with this desktop's input and clipboard interfaces
    #[cfg(any(target_os = "linux", windows))]
    #[command(subcommand)]
    Spike(spike::Spike),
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
        #[cfg(any(target_os = "linux", windows))]
        Command::Spike(spike) => spike::run(spike)?,
    }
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

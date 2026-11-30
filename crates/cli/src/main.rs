//! `mkc`: one self-contained executable per OS and CPU. It will hold the agent, the CLI and the
//! settings window; phase 0 implements `mkc probe`.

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

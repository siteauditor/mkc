//! Developer tasks for the mkc workspace, run as `cargo xtask <task>`.

mod dist;
mod imports;
mod keys;
mod package;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "Developer tasks for the mkc workspace")]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Regenerate crates/proto/src/keys/generated.rs from the Chromium key table
    GenKeys {
        /// Fail if the generated file is out of date instead of rewriting it
        #[arg(long)]
        check: bool,
    },
    /// Check that executables import only Windows system DLLs, or only glibc
    CheckImports {
        /// The executables to check
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// The newest glibc version a Linux executable may require
        #[arg(long, default_value = imports::GLIBC_BASELINE)]
        max_glibc: String,
    },
    /// Build the self-contained release executables into target/dist and check their imports
    Dist {
        /// A target to build; repeat for several (default: all four release targets)
        #[arg(long = "target")]
        targets: Vec<String>,
        /// The glibc version Linux builds link against
        #[arg(long, default_value = imports::GLIBC_BASELINE)]
        glibc: String,
    },
    /// Turn the executables in target/dist into a release's files in target/release-assets:
    /// the executables, .deb and .rpm packages, third-party notices and SHA256SUMS, with
    /// winget's manifests in target/winget
    Package {
        /// Where the executables are (default: target/dist)
        #[arg(long)]
        dist: Option<PathBuf>,
        /// Where the release's files go (default: target/release-assets)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Where the release's files will be downloaded from, for winget (default: the GitHub
        /// release of this version)
        #[arg(long)]
        url: Option<String>,
        /// Leave out a part: deb, rpm or winget; repeat for several
        #[arg(long)]
        without: Vec<String>,
    },
}

fn main() -> ExitCode {
    let result = match Cli::parse().task {
        Task::GenKeys { check } => keys::run(check),
        Task::CheckImports { files, max_glibc } => imports::run(&files, &max_glibc),
        Task::Dist { targets, glibc } => dist::run(&targets, &glibc),
        Task::Package {
            dist,
            out,
            url,
            without,
        } => package::run(&package::Options {
            dist,
            out,
            url,
            without,
        }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// The workspace root, which holds this crate's directory.
fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives inside the workspace")
}

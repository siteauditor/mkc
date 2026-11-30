//! `cargo xtask dist`: builds the self-contained release executables into `target/dist` and
//! checks what each one imports.

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::{imports, workspace_root};

/// Every release target: Linux and Windows, each on x86_64 and ARM64.
const TARGETS: [&str; 4] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
];

pub fn run(targets: &[String], glibc: &str) -> Result<()> {
    let baseline = imports::parse_version(glibc)
        .with_context(|| format!("{glibc} is not a glibc version such as 2.28"))?;
    let targets: Vec<&str> = if targets.is_empty() {
        TARGETS.to_vec()
    } else {
        targets.iter().map(String::as_str).collect()
    };
    let root = workspace_root();
    let dist = root.join("target").join("dist");
    std::fs::create_dir_all(&dist)?;

    let mut failed = Vec::new();
    for target in targets {
        let built = build(target, glibc)?;
        let report = imports::check(&built, baseline)?;
        report.print(&built);
        if !report.violations.is_empty() {
            failed.push(target);
            continue;
        }
        let suffix = if target.contains("-windows-") {
            ".exe"
        } else {
            ""
        };
        let name = format!("mkc-{}-{target}{suffix}", env!("CARGO_PKG_VERSION"));
        std::fs::copy(&built, dist.join(&name))?;
        println!("  copied to target/dist/{name}");
    }
    ensure!(
        failed.is_empty(),
        "import check failed for {}",
        failed.join(", ")
    );
    Ok(())
}

/// Builds `mkc` for one target and returns the executable's path.
fn build(target: &str, glibc: &str) -> Result<PathBuf> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut command = Command::new(cargo);
    let (target_arg, executable) = if target.ends_with("-linux-gnu") {
        // cargo-zigbuild links against Zig's stubs for the glibc version in the target suffix.
        command.arg("zigbuild");
        (format!("{target}.{glibc}"), "mkc")
    } else if target.ends_with("-windows-msvc") {
        // MSVC is native on Windows; elsewhere cargo-xwin supplies Microsoft's CRT and SDK.
        if cfg!(windows) {
            command.arg("build");
        } else {
            command.args(["xwin", "build"]);
            // For Windows on ARM, ring's build script compiles with clang's GNU-style driver,
            // which needs cargo-xwin's clang flags rather than its default clang-cl ones.
            if target.starts_with("aarch64-") {
                command.args(["--cross-compiler", "clang"]);
            }
        }
        (target.to_owned(), "mkc.exe")
    } else {
        bail!("unsupported target {target}; expected a *-linux-gnu or *-windows-msvc target");
    };
    command
        .args(["--release", "--locked", "--package", "mkc-cli", "--target"])
        .arg(&target_arg)
        .current_dir(workspace_root());
    println!("building {target_arg}");
    let status = command
        .status()
        .with_context(|| format!("running cargo for {target}"))?;
    ensure!(status.success(), "the {target} build failed");
    Ok(workspace_root()
        .join("target")
        .join(target)
        .join("release")
        .join(executable))
}

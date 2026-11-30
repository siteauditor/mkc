//! `mkc install --user`: run mkc in the background for this user, from login on, from a copy of
//! this executable in a fixed place. `mkc start` starts that copy again after a Quit or `mkc stop`.
//! `mkc uninstall --user` undoes it, and keeps the settings and the device key.
//!
//! - Linux: `~/.local/bin/mkc`, run by a systemd user service bound to the graphical session.
//! - Windows: `%LOCALAPPDATA%\Programs\mkc\mkc.exe`, run from the user's Run key, with its folder
//!   added to the user's `PATH`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::ipc::{self, Request};

/// What an installation set up.
#[derive(Debug)]
pub struct Installed {
    pub executable: PathBuf,
    /// How mkc starts at login.
    pub autostart: String,
}

/// Why `mkc start` cannot start mkc.
const NOT_INSTALLED: &str = "mkc is not installed for this user: `mkc install --user` sets it up \
                             and starts it, or `mkc run` runs it in this terminal";

/// Starts the installed agent unless one is running; false if one was.
pub async fn start_user() -> Result<bool> {
    if ipc::ask(&Request::Status).await?.is_some() {
        return Ok(false);
    }
    imp::start()?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if ipc::ask(&Request::Status).await.ok().flatten().is_some() {
            return Ok(true);
        }
    }
    bail!("mkc did not start; its log may say why")
}

/// Stops the running agent, if any, and waits until it is gone.
async fn stop_running_agent() -> Result<bool> {
    if ipc::ask(&Request::Stop).await?.is_none() {
        return Ok(false);
    }
    for _ in 0..50 {
        if ipc::ask(&Request::Status).await.ok().flatten().is_none() {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("the running agent did not stop; stop it with `mkc stop` and try again")
}

/// Copies this executable to `target`, unless it already runs from there.
fn copy_self(target: &Path) -> Result<()> {
    let current = std::env::current_exe().context("finding this executable")?;
    let same = match (current.canonicalize(), target.canonicalize()) {
        (Ok(current), Ok(target)) => current == target,
        _ => false,
    };
    if same {
        return Ok(());
    }
    let dir = target.parent().context("the target has no directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // Copy beside the target and rename over it, so that a running copy is never half-written.
    let temporary = target.with_extension("new");
    std::fs::copy(&current, &temporary)
        .with_context(|| format!("copying mkc to {}", temporary.display()))?;
    std::fs::rename(&temporary, target)
        .with_context(|| format!("moving mkc into {}", target.display()))?;
    Ok(())
}

fn agent_arguments(receive_only: bool) -> Vec<&'static str> {
    let mut arguments = vec!["agent"];
    if receive_only {
        arguments.push("--receive-only");
    }
    arguments
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use anyhow::{Context, Result, bail};

    use super::{Installed, NOT_INSTALLED, agent_arguments, copy_self, stop_running_agent};

    const UNIT: &str = "mkc.service";

    fn home() -> Result<PathBuf> {
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .context("$HOME is not set")
    }

    fn config_home() -> Result<PathBuf> {
        match std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
            Some(dir) => Ok(PathBuf::from(dir)),
            None => Ok(home()?.join(".config")),
        }
    }

    fn unit_path() -> Result<PathBuf> {
        Ok(config_home()?.join("systemd").join("user").join(UNIT))
    }

    /// The systemd user unit that runs `executable` while the user is signed in.
    pub(super) fn unit(executable: &std::path::Path, receive_only: bool) -> String {
        let arguments = agent_arguments(receive_only).join(" ");
        format!(
            "[Unit]\n\
             Description=mkc: one mouse, keyboard and clipboard for several machines\n\
             PartOf=graphical-session.target\n\
             After=graphical-session.target\n\
             # A refused permission must not become a loop of consent dialogs.\n\
             StartLimitIntervalSec=120\n\
             StartLimitBurst=3\n\
             \n\
             [Service]\n\
             ExecStart=\"{}\" {arguments}\n\
             Restart=on-failure\n\
             RestartSec=5\n\
             \n\
             [Install]\n\
             WantedBy=graphical-session.target\n",
            executable.display()
        )
    }

    fn systemctl(arguments: &[&str]) -> Result<()> {
        let status = Command::new("systemctl")
            .arg("--user")
            .args(arguments)
            .status()
            .context("running systemctl")?;
        if !status.success() {
            bail!("`systemctl --user {}` failed", arguments.join(" "));
        }
        Ok(())
    }

    /// Starts the installed service.
    pub(super) fn start() -> Result<()> {
        if !unit_path()?.exists() {
            bail!(NOT_INSTALLED);
        }
        // A service that failed too often in a row refuses to start until this is cleared.
        let _ = Command::new("systemctl")
            .args(["--user", "reset-failed", UNIT])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        systemctl(&["start", UNIT])
    }

    pub async fn install_user(receive_only: bool) -> Result<Installed> {
        let executable = home()?.join(".local").join("bin").join("mkc");
        stop_running_agent().await?;
        copy_self(&executable)?;
        mkc_platform_linux::desktop_entry::install(&executable)?;
        let unit_path = unit_path()?;
        if let Some(dir) = unit_path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(&unit_path, unit(&executable, receive_only))
            .with_context(|| format!("writing {}", unit_path.display()))?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", UNIT])?;
        // Restart rather than start, so that a reinstall runs the new copy.
        systemctl(&["restart", UNIT])?;
        Ok(Installed {
            executable,
            autostart: format!("the systemd user service {}", unit_path.display()),
        })
    }

    pub async fn uninstall_user() -> Result<Vec<String>> {
        let mut removed = Vec::new();
        let unit_path = unit_path()?;
        if unit_path.exists() {
            let _ = systemctl(&["disable", "--now", UNIT]);
            std::fs::remove_file(&unit_path)
                .with_context(|| format!("removing {}", unit_path.display()))?;
            let _ = systemctl(&["daemon-reload"]);
            removed.push(format!("the systemd user service {}", unit_path.display()));
        }
        if stop_running_agent().await? {
            removed.push("the running agent".to_owned());
        }
        let executable = home()?.join(".local").join("bin").join("mkc");
        if executable.exists() {
            std::fs::remove_file(&executable)
                .with_context(|| format!("removing {}", executable.display()))?;
            removed.push(executable.display().to_string());
        }
        if mkc_platform_linux::desktop_entry::is_installed() {
            removed.push(
                mkc_platform_linux::desktop_entry::remove()?
                    .display()
                    .to_string(),
            );
        }
        Ok(removed)
    }
}

#[cfg(windows)]
mod imp {
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use anyhow::{Context, Result, bail};
    use mkc_platform_windows::autostart;

    use super::{Installed, NOT_INSTALLED, agent_arguments, copy_self, stop_running_agent};

    /// The name of mkc's value under the Run key.
    const RUN_VALUE: &str = "mkc";
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    fn install_dir() -> Result<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA")
            .filter(|dir| !dir.is_empty())
            .context("%LOCALAPPDATA% is not set")?;
        Ok(PathBuf::from(base).join("Programs").join("mkc"))
    }

    /// Starts the agent with no console and no ties to this process.
    fn spawn(executable: &Path, arguments: &[impl AsRef<std::ffi::OsStr>]) -> Result<()> {
        Command::new(executable)
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .context("starting the agent")?;
        Ok(())
    }

    /// The arguments of a Run value that `install_user` wrote: a quoted path, then plain words.
    pub(super) fn arguments_of(command: &str) -> Option<Vec<String>> {
        let (_, arguments) = command.strip_prefix('"')?.split_once('"')?;
        Some(arguments.split_whitespace().map(str::to_owned).collect())
    }

    /// Starts the installed copy as sign-in would, with the arguments its Run value holds.
    pub(super) fn start() -> Result<()> {
        let executable = install_dir()?.join("mkc.exe");
        if !executable.exists() {
            bail!(NOT_INSTALLED);
        }
        let arguments = autostart::run_value(RUN_VALUE)?
            .as_deref()
            .and_then(arguments_of)
            .unwrap_or_else(|| vec!["agent".to_owned()]);
        spawn(&executable, &arguments)
    }

    pub async fn install_user(receive_only: bool) -> Result<Installed> {
        let dir = install_dir()?;
        let executable = dir.join("mkc.exe");
        // Windows keeps a running executable locked, so the old agent stops first.
        stop_running_agent().await?;
        copy_self(&executable)?;
        let arguments = agent_arguments(receive_only);
        let command = format!("\"{}\" {}", executable.display(), arguments.join(" "));
        autostart::set_run_value(RUN_VALUE, &command)?;
        autostart::add_to_user_path(&dir)?;
        spawn(&executable, &arguments)?;
        Ok(Installed {
            executable,
            autostart: "the Run key of this user's registry".to_owned(),
        })
    }

    pub async fn uninstall_user() -> Result<Vec<String>> {
        let mut removed = Vec::new();
        if autostart::remove_run_value(RUN_VALUE)? {
            removed.push("the Run key entry".to_owned());
        }
        let dir = install_dir()?;
        if autostart::remove_from_user_path(&dir)? {
            removed.push(format!("{} from PATH", dir.display()));
        }
        if stop_running_agent().await? {
            removed.push("the running agent".to_owned());
        }
        let executable = dir.join("mkc.exe");
        if executable.exists() {
            match std::fs::remove_file(&executable) {
                Ok(()) => removed.push(executable.display().to_string()),
                // Running uninstall from the installed copy leaves that copy behind.
                Err(_) => removed.push(format!(
                    "nothing at {}, which is running now; delete it afterwards",
                    executable.display()
                )),
            }
        }
        Ok(removed)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    use anyhow::{Result, bail};

    use super::Installed;

    pub(super) fn start() -> Result<()> {
        bail!("mkc cannot install itself on this OS yet")
    }

    pub async fn install_user(_receive_only: bool) -> Result<Installed> {
        bail!("mkc cannot install itself on this OS yet")
    }

    pub async fn uninstall_user() -> Result<Vec<String>> {
        bail!("mkc cannot install itself on this OS yet")
    }
}

pub use imp::{install_user, uninstall_user};

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;

    use super::imp::unit;

    #[test]
    fn the_unit_runs_the_agent_with_the_session() {
        let text = unit(Path::new("/home/u/.local/bin/mkc"), true);
        assert!(text.contains("\nExecStart=\"/home/u/.local/bin/mkc\" agent --receive-only\n"));
        assert!(text.contains("\nPartOf=graphical-session.target\n"));
        assert!(text.contains("\nWantedBy=graphical-session.target\n"));
        assert!(text.contains("\nStartLimitBurst=3\n"));
        assert!(!unit(Path::new("/x"), false).contains("--receive-only"));
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::imp::arguments_of;

    #[test]
    fn start_reuses_the_arguments_of_the_run_value() {
        let command = r#""C:\Users\a b\AppData\Local\Programs\mkc\mkc.exe" agent --receive-only"#;
        assert_eq!(
            arguments_of(command).expect("a quoted path"),
            ["agent", "--receive-only"]
        );
        assert_eq!(
            arguments_of(r#""C:\mkc.exe" agent"#).expect("a quoted path"),
            ["agent"]
        );
        assert!(arguments_of(r"C:\mkc.exe agent").is_none());
    }
}

//! `mkc install --user`: run mkc in the background for this user, from login on, from a copy of
//! this executable in a fixed place. `mkc start` starts that copy again after a Quit or `mkc stop`.
//! `mkc uninstall --user` undoes it, and keeps the settings and the device key.
//!
//! - Linux: `~/.local/bin/mkc`, run by a systemd user service bound to the graphical session.
//!   Desktops that never start systemd's graphical session, as Xfce and MATE may not, run an XDG
//!   autostart entry instead, which hands the session's display to systemd and starts the
//!   service; where the service runs already, it does nothing.
//! - Windows: `%LOCALAPPDATA%\Programs\mkc\mkc.exe`, run from the user's Run key, with its folder
//!   added to the user's `PATH`.
//!
//! `mkc install --system`, on Windows only, takes an administrator. It installs
//! `%ProgramFiles%\mkc\mkc.exe` as a Windows service, which runs mkc as the system account in the
//! session at the console: from the sign-in screen on, and also at the lock screen and admin
//! prompts. It replaces this user's own mkc, and takes over its settings and device key, so peers
//! keep trusting this PC. `mkc uninstall --system` removes the service, and keeps its files.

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

/// Starts the installed agent unless one is running; false if one was. `from_session` is the
/// autostart entry's start, at sign-in: on Linux it first tells systemd which display the
/// session has, which desktops without systemd integration never do.
pub async fn start_user_from(from_session: bool) -> Result<bool> {
    #[cfg(target_os = "linux")]
    if from_session {
        imp::import_session_environment();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = from_session;
    start_user().await
}

/// Starts the installed agent unless one is running; false if one was.
pub async fn start_user() -> Result<bool> {
    if ipc::ask(&Request::Status).await?.is_some() {
        return Ok(false);
    }
    #[cfg(windows)]
    if mkc_platform_windows::service::installed() {
        mkc_platform_windows::service::start().context(
            "mkc runs as a Windows service on this PC; an administrator can start it with \
             `sc start mkc`",
        )?;
    } else {
        imp::start()?;
    }
    #[cfg(not(windows))]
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

    pub async fn install_system() -> Result<Installed> {
        bail!(
            "`mkc install --system` is for Windows, whose lock screen and admin prompts no user \
             program reaches; on Linux, `mkc install --user` is all there is"
        )
    }

    pub async fn uninstall_system() -> Result<Vec<String>> {
        bail!("`mkc uninstall --system` is for Windows; on Linux, use `mkc uninstall --user`")
    }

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

    fn autostart_path() -> Result<PathBuf> {
        Ok(config_home()?.join("autostart").join("mkc.desktop"))
    }

    /// The XDG autostart entry, for desktops that never start systemd's graphical session.
    pub(super) fn autostart_entry(executable: &std::path::Path) -> String {
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=mkc\n\
             Comment=Starts mkc's systemd user service, where the desktop does not\n\
             Exec={} start --session\n\
             NoDisplay=true\n\
             X-GNOME-Autostart-Phase=Applications\n",
            mkc_platform_linux::desktop_entry::exec_quote(executable)
        )
    }

    /// The variables a graphical session sets, which systemd user services need to reach it.
    const SESSION_VARIABLES: [&str; 6] = [
        "DISPLAY",
        "XAUTHORITY",
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "DBUS_SESSION_BUS_ADDRESS",
    ];

    /// Hands systemd's user manager this session's display, for the service to use.
    pub(super) fn import_session_environment() {
        let set: Vec<&str> = SESSION_VARIABLES
            .into_iter()
            .filter(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
            .collect();
        if !set.is_empty() {
            let _ = Command::new("systemctl")
                .args(["--user", "import-environment"])
                .args(&set)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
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
        let autostart = autostart_path()?;
        if let Some(dir) = autostart.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(&autostart, autostart_entry(&executable))
            .with_context(|| format!("writing {}", autostart.display()))?;
        // This session may lack systemd integration too.
        import_session_environment();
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
        let autostart = autostart_path()?;
        if autostart.exists() {
            std::fs::remove_file(&autostart)
                .with_context(|| format!("removing {}", autostart.display()))?;
            removed.push(format!("the autostart entry {}", autostart.display()));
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

    use std::time::Duration;

    use anyhow::{Context, Result, bail, ensure};
    use mkc_platform_windows::{autostart, security, service};

    use super::{Installed, NOT_INSTALLED, agent_arguments, copy_self, stop_running_agent};
    use crate::config::Paths;
    use crate::ipc::{self, Request};
    use crate::keys;

    /// What the firewall rule for the service's mkc is called.
    const FIREWALL_RULE: &str = "mkc";

    fn system_dir() -> Result<PathBuf> {
        let base = std::env::var_os("ProgramFiles")
            .filter(|dir| !dir.is_empty())
            .context("%ProgramFiles% is not set")?;
        Ok(PathBuf::from(base).join("mkc"))
    }

    fn netsh(arguments: &[&str], program: Option<&Path>) -> Result<bool> {
        let mut command = Command::new("netsh");
        command
            .args(["advfirewall", "firewall"])
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(program) = program {
            // netsh reads its own quoting, which a path with spaces needs.
            command.raw_arg(format!("program=\"{}\"", program.display()));
        }
        Ok(command.status().context("running netsh")?.success())
    }

    /// Lets the service's mkc receive on private and domain networks. Windows asks the user
    /// about a program that listens, but never about one the system account runs.
    fn allow_through_firewall(executable: &Path) -> Result<()> {
        let name = format!("name={FIREWALL_RULE}");
        let _ = netsh(&["delete", "rule", &name], None);
        let added = netsh(
            &[
                "add",
                "rule",
                &name,
                "dir=in",
                "action=allow",
                "protocol=UDP",
                "profile=private,domain",
                "enable=yes",
            ],
            Some(executable),
        )?;
        ensure!(added, "netsh did not add the firewall rule for mkc");
        Ok(())
    }

    /// The installed service's mkc in this session answers, or the wait ends.
    async fn wait_for_agent(patience: Duration) -> bool {
        let deadline = std::time::Instant::now() + patience;
        while std::time::Instant::now() < deadline {
            if ipc::ask(&Request::Status).await.ok().flatten().is_some() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        false
    }

    pub async fn install_system() -> Result<Installed> {
        ensure!(
            security::is_elevated(),
            "`mkc install --system` sets up a Windows service, which takes an administrator: run \
             it in a terminal opened with Run as administrator"
        );
        // This user's own mkc gives way, keeping its files.
        if !service::installed() {
            let _ = uninstall_user().await?;
        }
        // Windows keeps a running executable locked, so the service stops first.
        service::stop(Duration::from_secs(20))?;
        let dir = system_dir()?;
        let executable = dir.join("mkc.exe");
        copy_self(&executable)?;

        let system = Paths::system()?;
        let data = system
            .config
            .parent()
            .context("the service's settings have no folder")?;
        std::fs::create_dir_all(data).with_context(|| format!("creating {}", data.display()))?;
        security::protect_dir(data)?;
        // The service keeps this user's settings and key, so peers keep trusting this PC.
        let user = Paths::locate()?;
        if !system.config.exists() && user.config.exists() {
            std::fs::copy(&user.config, &system.config)
                .with_context(|| format!("copying the settings to {}", system.config.display()))?;
        }
        keys::hand_over(&user.key, &system.key)?;

        allow_through_firewall(&executable)?;
        autostart::add_to_machine_path(&dir)?;
        service::install(
            &format!("\"{}\" service", executable.display()),
            "mkc",
            "Shares one mouse, keyboard and clipboard with other machines, also at the sign-in \
             screen, the lock screen and admin prompts.",
        )?;
        service::start()?;
        if !wait_for_agent(Duration::from_secs(20)).await {
            bail!(
                "the mkc service started, but mkc did not answer in this session; {} may say why",
                system.log.with_file_name("service.log").display()
            );
        }
        Ok(Installed {
            executable,
            autostart: "the Windows service mkc, which runs mkc as the system account in the \
                        session at the console"
                .to_owned(),
        })
    }

    pub async fn uninstall_system() -> Result<Vec<String>> {
        ensure!(
            security::is_elevated(),
            "`mkc uninstall --system` removes a Windows service, which takes an administrator: \
             run it in a terminal opened with Run as administrator"
        );
        let mut removed = Vec::new();
        service::stop(Duration::from_secs(20))?;
        if service::remove()? {
            removed.push("the Windows service mkc".to_owned());
        }
        if netsh(&["delete", "rule", &format!("name={FIREWALL_RULE}")], None)? {
            removed.push("the firewall rule mkc".to_owned());
        }
        let dir = system_dir()?;
        if autostart::remove_from_machine_path(&dir)? {
            removed.push(format!("{} from PATH", dir.display()));
        }
        let executable = dir.join("mkc.exe");
        if executable.exists() {
            match std::fs::remove_file(&executable) {
                Ok(()) => removed.push(executable.display().to_string()),
                Err(_) => removed.push(format!(
                    "nothing at {}, which is running now; delete it afterwards",
                    executable.display()
                )),
            }
        }
        Ok(removed)
    }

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
        if service::installed() {
            bail!(
                "mkc runs as a Windows service on this PC; `mkc uninstall --system`, as an \
                 administrator, removes it first"
            );
        }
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

    pub async fn install_system() -> Result<Installed> {
        bail!("mkc cannot install itself on this OS yet")
    }

    pub async fn uninstall_system() -> Result<Vec<String>> {
        bail!("mkc cannot install itself on this OS yet")
    }

    pub async fn uninstall_user() -> Result<Vec<String>> {
        bail!("mkc cannot install itself on this OS yet")
    }
}

pub use imp::{install_system, install_user, uninstall_system, uninstall_user};

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;

    use super::imp::{autostart_entry, unit};

    #[test]
    fn desktops_without_systemd_sessions_start_the_unit_at_sign_in() {
        let text = autostart_entry(Path::new("/home/u/.local/bin/mkc"));
        assert!(text.starts_with("[Desktop Entry]\n"));
        assert!(text.contains("\nExec=\"/home/u/.local/bin/mkc\" start --session\n"));
        assert!(text.contains("\nNoDisplay=true\n"));
    }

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

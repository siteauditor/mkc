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
    /// Anything else the user should know, one sentence each.
    pub notes: Vec<String>,
}

/// Why `mkc start` cannot start mkc.
const NOT_INSTALLED: &str = "mkc is not installed for this user: `mkc install --user` sets it up \
                             and starts it, or `mkc run` runs it in this terminal";

/// Whether mkc is set up to start here: for this user, or as the Windows service.
pub fn is_installed() -> bool {
    imp::is_installed()
}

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
    let log = crate::config::Paths::current()
        .map(|paths| paths.log.display().to_string())
        .unwrap_or_else(|_| "its log".to_owned());
    if cfg!(target_os = "linux") {
        bail!("mkc did not start: `mkc log`, {log} or `journalctl --user -u mkc -e` may say why")
    }
    bail!("mkc did not start: `mkc log` or {log} may say why")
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
    // Only its owner may change it, whatever the copy came from: a USB stick's files may be
    // anyone's to write.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("setting the permissions of {}", temporary.display()))?;
    }
    // The download's mark of the web would have Windows warn at every start.
    #[cfg(windows)]
    {
        let mut stream = temporary.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let _ = std::fs::remove_file(PathBuf::from(stream));
    }
    let Err(err) = std::fs::rename(&temporary, target) else {
        return Ok(());
    };
    // Windows keeps a running executable from being replaced, but not from being renamed: a
    // settings window may still run the old copy.
    #[cfg(windows)]
    {
        let old = target.with_extension("old");
        let _ = std::fs::remove_file(&old);
        if std::fs::rename(target, &old).is_ok() {
            if std::fs::rename(&temporary, target).is_ok() {
                return Ok(());
            }
            let _ = std::fs::rename(&old, target);
        }
    }
    let _ = std::fs::remove_file(&temporary);
    Err(err).with_context(|| format!("moving mkc into {}", target.display()))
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

    /// This executable, if a package manager installed it: it lives under `/usr` or `/opt`.
    fn packaged() -> Option<PathBuf> {
        let current = std::env::current_exe().ok()?.canonicalize().ok()?;
        (current.starts_with("/usr") || current.starts_with("/opt")).then_some(current)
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

    pub fn is_installed() -> bool {
        unit_path().is_ok_and(|path| path.exists())
            || autostart_path().is_ok_and(|path| path.exists())
    }

    fn unit_path() -> Result<PathBuf> {
        Ok(config_home()?.join("systemd").join("user").join(UNIT))
    }

    fn autostart_path() -> Result<PathBuf> {
        Ok(config_home()?.join("autostart").join("mkc.desktop"))
    }

    /// Marks an autostart entry that runs mkc itself, without systemd.
    const DIRECT: &str = "X-mkc-Direct=true";

    /// Whether this session has systemd's user manager, which runs mkc's service.
    fn has_user_systemd() -> bool {
        Command::new("systemctl")
            .args(["--user", "show-environment"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// The autostart entry that runs mkc itself, where there is no systemd user manager.
    pub(super) fn direct_autostart_entry(
        executable: &std::path::Path,
        receive_only: bool,
    ) -> String {
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=mkc\n\
             Comment=Shares one mouse, keyboard and clipboard across machines\n\
             Exec={} {}\n\
             NoDisplay=true\n\
             X-GNOME-Autostart-Phase=Applications\n\
             {DIRECT}\n",
            mkc_platform_linux::desktop_entry::exec_quote(executable),
            agent_arguments(receive_only).join(" ")
        )
    }

    /// Starts mkc in the background, in a process group of its own, so that it outlives this
    /// command and its terminal.
    fn spawn_agent(executable: &std::path::Path, arguments: &[&str]) -> Result<()> {
        use std::os::unix::process::CommandExt;
        Command::new(executable)
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .context("starting mkc")?;
        Ok(())
    }

    /// What to add to the configuration of compositors that run no autostart entries, such as
    /// Sway and Hyprland: their users start programs from their own configuration files.
    fn compositor_notes(executable: &std::path::Path) -> Vec<String> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let command = format!("{} start --session", executable.display());
        let line = if desktop.contains("sway") {
            Some(("~/.config/sway/config", format!("exec {command}")))
        } else if desktop.contains("hyprland") {
            Some((
                "~/.config/hypr/hyprland.conf",
                format!("exec-once = {command}"),
            ))
        } else if desktop.contains("i3") {
            Some((
                "~/.config/i3/config",
                format!("exec --no-startup-id {command}"),
            ))
        } else if desktop.contains("niri") {
            Some((
                "~/.config/niri/config.kdl",
                format!(
                    "spawn-at-startup \"{}\" \"start\" \"--session\"",
                    executable.display()
                ),
            ))
        } else if desktop.contains("river") {
            Some((
                "~/.config/river/init",
                format!("riverctl spawn \"{command}\""),
            ))
        } else {
            None
        };
        line.map(|(file, line)| {
            format!(
                "This compositor may run no autostart entries: to start mkc at sign-in, add this \
                 line to {file}: {line}"
            )
        })
        .into_iter()
        .collect()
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
            // Without systemd's user manager, the autostart entry runs mkc itself.
            let autostart = autostart_path()?;
            if std::fs::read_to_string(&autostart).is_ok_and(|text| text.contains(DIRECT)) {
                let executable = home()?.join(".local").join("bin").join("mkc");
                return spawn_agent(&executable, &agent_arguments(false));
            }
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
        stop_running_agent().await?;
        // A packaged mkc stays where its package manager put it, so that its updates reach the
        // mkc that runs; a downloaded one goes to ~/.local/bin.
        let downloaded = home()?.join(".local").join("bin").join("mkc");
        let packaged = packaged();
        let executable = match &packaged {
            Some(executable) => executable.clone(),
            None => {
                copy_self(&downloaded)?;
                downloaded.clone()
            }
        };
        let mut notes = compositor_notes(&executable);
        // A copy an earlier download put in ~/.local/bin would come first on PATH, and run
        // instead of the package's.
        if packaged.is_some() && downloaded.exists() {
            std::fs::remove_file(&downloaded)
                .with_context(|| format!("removing {}", downloaded.display()))?;
            notes.push(format!(
                "Removed the earlier copy {}: the package's mkc runs now.",
                downloaded.display()
            ));
        }
        if packaged.is_some() && mkc_platform_linux::desktop_entry::system_entry().is_some() {
            // The package's own menu entry names mkc: a copy of this user's would only shadow
            // it, and outlive it.
            mkc_platform_linux::desktop_entry::remove()?;
        } else {
            mkc_platform_linux::desktop_entry::install(&executable)?;
        }
        if !has_user_systemd() {
            // No systemd user manager here, as on distributions without systemd: the autostart
            // entry runs mkc itself at sign-in, and mkc starts now the same way.
            let autostart = autostart_path()?;
            if let Some(dir) = autostart.parent() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
            }
            std::fs::write(
                &autostart,
                direct_autostart_entry(&executable, receive_only),
            )
            .with_context(|| format!("writing {}", autostart.display()))?;
            spawn_agent(&executable, &agent_arguments(receive_only))?;
            notes.push(
                "This session has no systemd user manager, so mkc runs from the autostart entry \
                 rather than as a service."
                    .to_owned(),
            );
            return Ok(Installed {
                executable,
                autostart: format!("the autostart entry {}", autostart.display()),
                notes,
            });
        }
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
            notes,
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
        if mkc_platform_linux::desktop_entry::is_own() {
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
    use mkc_platform_windows::{autostart, folders, security, service, shortcut};

    use super::{Installed, NOT_INSTALLED, agent_arguments, copy_self, stop_running_agent};
    use crate::config::Paths;
    use crate::ipc::{self, Request};
    use crate::keys;

    /// What the firewall rule for the service's mkc is called.
    const FIREWALL_RULE: &str = "mkc";

    /// The service's executable's folder. Windows names it: the user who started an elevated
    /// installer could point `%ProgramFiles%` somewhere of theirs.
    fn system_dir() -> Result<PathBuf> {
        Ok(folders::program_files()?.join("mkc"))
    }

    fn netsh(arguments: &[&str], program: Option<&Path>) -> Result<bool> {
        // By its full path: a bare name is looked for beside this executable first.
        let mut command = Command::new(folders::system32()?.join("netsh.exe"));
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
        let upgrading = service::installed();
        // Windows keeps a running executable locked, so the service stops first.
        service::stop(Duration::from_secs(20))?;
        let mut notes = Vec::new();
        let executable = match set_up_service(&mut notes).await {
            Ok(executable) => executable,
            Err(err) => {
                // Whatever ran before runs again: this user's own mkc never stopped, and an
                // older service starts once more.
                if upgrading {
                    let _ = service::start();
                }
                return Err(err);
            }
        };
        // This user's own mkc gives way only now, keeping its files: it held the port.
        if !upgrading {
            let _ = uninstall_user().await?;
            let _ = shortcut::create(true, &executable);
        }
        service::start()?;
        if !wait_for_agent(Duration::from_secs(20)).await {
            bail!(
                "the mkc service started, but mkc did not answer in this session; {} may say why",
                Paths::system()?.log.with_file_name("service.log").display()
            );
        }
        if let Some(signed_in) = security::console_user_name()
            && let Ok(me) = std::env::var("USERNAME")
            && !signed_in.eq_ignore_ascii_case(&me)
        {
            notes.push(format!(
                "This ran as {me}, while {signed_in} is signed in: the service took {me}'s \
                 settings and key, not {signed_in}'s. Machines {signed_in} paired must be paired \
                 again, and mkc running for {signed_in} has been asked to stop."
            ));
        }
        Ok(Installed {
            executable,
            autostart: "the Windows service mkc, which runs mkc as the system account in the \
                        session at the console"
                .to_owned(),
            notes,
        })
    }

    /// Copies mkc, its settings and key into place for the service, and registers the service,
    /// without starting it. Returns the service's executable.
    async fn set_up_service(notes: &mut Vec<String>) -> Result<PathBuf> {
        let dir = system_dir()?;
        let executable = dir.join("mkc.exe");
        copy_self(&executable)?;

        let system = Paths::system()?;
        let data = system
            .config
            .parent()
            .context("the service's settings have no folder")?;
        if let security::Secured::Replaced { aside, reason } = security::secure_service_dir(data)? {
            notes.push(format!(
                "{} {reason}, so mkc did not use it: it is now {}.",
                data.display(),
                aside.display()
            ));
        }
        // The service keeps this user's settings and key, so peers keep trusting this PC; the
        // machines paired in either mode are trusted after.
        let user = Paths::locate()?;
        let added = merge_peers(&user.config, &system.config)?;
        if !added.is_empty() {
            // Whatever could edit this user's settings chose these; the administrator sees them.
            notes.push(format!(
                "The service trusts the machines this user paired: {}.",
                added.join(", ")
            ));
        }
        keys::hand_over(&user.key, &system.key)?;

        // A firewall that cannot take the rule, such as another vendor's, need not stop mkc.
        if let Err(err) = allow_through_firewall(&executable) {
            notes.push(format!(
                "Windows' firewall did not take mkc's rule ({err:#}): let mkc in on UDP 24802 in \
                 whatever firewall this PC has."
            ));
        }
        autostart::add_to_machine_path(&dir)?;
        // Everyone's Start menu opens the settings window; this user's own one goes.
        let _ = shortcut::remove(false);
        if let Err(err) = shortcut::create(true, &executable) {
            notes.push(format!("No Start menu shortcut: {err:#}."));
        }
        if let Err(err) = list(true, &executable) {
            notes.push(format!("Not listed among the installed apps: {err:#}."));
        }
        service::install(
            &format!("\"{}\" service", executable.display()),
            "mkc",
            "Shares one mouse, keyboard and clipboard with other machines, also at the sign-in \
             screen, the lock screen and admin prompts.",
        )?;
        Ok(executable)
    }

    /// Lists the installed `executable` among Windows' installed apps: for every user with
    /// `machine`, as the service is, or for this user. Settings removes it with `mkc uninstall`.
    fn list(machine: bool, executable: &Path) -> Result<()> {
        let uninstall = if machine {
            format!("\"{}\" uninstall --system", executable.display())
        } else {
            format!("\"{}\" uninstall", executable.display())
        };
        autostart::list_installed(
            machine,
            &autostart::Listing {
                version: env!("CARGO_PKG_VERSION"),
                publisher: PUBLISHER,
                executable,
                uninstall: &uninstall,
            },
        )
    }

    /// Who publishes mkc, as Windows lists it.
    const PUBLISHER: &str = "The mkc developers";

    /// Adds the peers in the settings at `from` to those at `to`, creating them from `from` if
    /// there are none yet, and returns the names added.
    fn merge_peers(from: &Path, to: &Path) -> Result<Vec<String>> {
        let Some(source) = crate::config::Config::load(from)? else {
            return Ok(Vec::new());
        };
        let mut target = match crate::config::Config::load(to)? {
            Some(target) => target,
            None => {
                source.save(to)?;
                return Ok(source.peers.iter().map(|peer| peer.name.clone()).collect());
            }
        };
        let mut added = Vec::new();
        for peer in source.peers {
            let known = target
                .peers
                .iter()
                .any(|known| known.fingerprint == peer.fingerprint);
            if !known && target.set_peer(peer.clone()).is_ok() {
                added.push(peer.name);
            }
        }
        if !added.is_empty() {
            target.save(to)?;
        }
        Ok(added)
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
        if shortcut::remove(true).unwrap_or(false) {
            removed.push("the Start menu shortcut".to_owned());
        }
        if autostart::unlist_installed(true).unwrap_or(false) {
            removed.push("mkc from the installed apps".to_owned());
        }
        let executable = dir.join("mkc.exe");
        if executable.exists() {
            match std::fs::remove_file(&executable) {
                Ok(()) => removed.push(executable.display().to_string()),
                Err(_) => {
                    delete_after_exit(&executable, &dir)?;
                    removed.push(format!(
                        "{}, in a moment, once this command has ended",
                        executable.display()
                    ));
                }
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
        let mut notes = Vec::new();
        if let Err(err) = list(false, &executable) {
            notes.push(format!("Not listed among the installed apps: {err:#}."));
        }
        if let Err(err) = shortcut::create(false, &executable) {
            notes.push(format!("No Start menu shortcut: {err:#}."));
        }
        spawn(&executable, &arguments)?;
        Ok(Installed {
            executable,
            autostart: "the Run key of this user's registry".to_owned(),
            notes,
        })
    }

    pub async fn uninstall_user() -> Result<Vec<String>> {
        let mut removed = Vec::new();
        if autostart::remove_run_value(RUN_VALUE)? {
            removed.push("the Run key entry".to_owned());
        }
        if autostart::unlist_installed(false).unwrap_or(false) {
            removed.push("mkc from this user's installed apps".to_owned());
        }
        let dir = install_dir()?;
        if autostart::remove_from_user_path(&dir)? {
            removed.push(format!("{} from PATH", dir.display()));
        }
        if shortcut::remove(false).unwrap_or(false) {
            removed.push("the Start menu shortcut".to_owned());
        }
        if stop_running_agent().await? {
            removed.push("the running agent".to_owned());
        }
        let executable = dir.join("mkc.exe");
        for leftover in ["new", "old"] {
            let _ = std::fs::remove_file(executable.with_extension(leftover));
        }
        if executable.exists() {
            match std::fs::remove_file(&executable) {
                Ok(()) => {
                    let _ = std::fs::remove_dir(&dir);
                    removed.push(executable.display().to_string());
                }
                // `mkc uninstall` typed in a terminal runs the installed copy itself, which
                // Windows keeps while it runs: a helper deletes it once this one has ended.
                Err(_) => {
                    delete_after_exit(&executable, &dir)?;
                    removed.push(format!(
                        "{}, in a moment, once this command has ended",
                        executable.display()
                    ));
                }
            }
        }
        Ok(removed)
    }

    /// Deletes `executable` and its folder `dir` a few seconds after this process ends, by a
    /// hidden command prompt of Windows' own.
    fn delete_after_exit(executable: &Path, dir: &Path) -> Result<()> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new(folders::system32()?.join("cmd.exe"))
            .raw_arg(format!(
                "/d /c timeout /t 3 /nobreak >nul & del /f /q \"{}\" & rmdir \"{}\"",
                executable.display(),
                dir.display()
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()
            .context("arranging to delete mkc once this command ends")?;
        Ok(())
    }

    pub fn is_installed() -> bool {
        service::installed() || autostart::run_value(RUN_VALUE).ok().flatten().is_some()
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    use anyhow::{Result, bail};

    use super::Installed;

    pub(super) fn start() -> Result<()> {
        bail!("mkc cannot install itself on this OS yet")
    }

    pub fn is_installed() -> bool {
        false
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

    use super::imp::{autostart_entry, direct_autostart_entry, unit};

    #[test]
    fn without_systemd_the_autostart_entry_runs_mkc_itself() {
        let text = direct_autostart_entry(Path::new("/home/u/.local/bin/mkc"), true);
        assert!(text.contains("\nExec=\"/home/u/.local/bin/mkc\" agent --receive-only\n"));
        assert!(text.contains("\nX-mkc-Direct=true\n"));
    }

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

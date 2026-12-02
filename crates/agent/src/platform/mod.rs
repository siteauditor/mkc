//! The desktop side of the agent: capture, injection, cursor placement and the clipboard, behind
//! one command and event interface per OS.
//!
//! The engine never touches the desktop directly. It sends [`Command`]s and receives [`Event`]s,
//! and each OS module runs them on whatever threads or tasks its APIs need.

use mkc_core::input::InputEvent;
use mkc_core::layout::Edge;
use mkc_proto::message::{Locks, Monitor};
use mkc_proto::{HidUsage, PointerButton};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod wlr;
#[cfg(target_os = "linux")]
mod x11;

/// What the engine asks of the desktop.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Report the pointer reaching these edges, the ones that lead to connected peers. An empty
    /// list stops edge watching, as while another machine controls this one.
    Watch(Vec<Edge>),
    /// Peers now sit beyond these edges, connected or not: prepare to watch any of them, as
    /// Linux's capture barriers must be set up before they are armed.
    Edges(Vec<Edge>),
    /// The pointer left through `edge`: capture all input and hide the pointer.
    Capture { edge: Edge },
    /// Stop capturing; the pointer comes back through `edge`, at `fraction` along it.
    Uncapture { edge: Edge, fraction: f32 },
    /// An edge hit that leads nowhere after all; release any capture it began.
    Decline { edge: Edge, fraction: f32 },
    /// Another machine's pointer arrives through `edge`, at `fraction` along it: place the
    /// pointer, press what that machine holds and match its lock keys.
    Enter {
        edge: Edge,
        fraction: f32,
        keys: Vec<HidUsage>,
        buttons: Vec<PointerButton>,
        locks: Option<Locks>,
    },
    /// Inject one event from the controlling machine. Motion that would push the pointer past an
    /// outer edge stops at it and is reported as [`Event::PointerExit`].
    Inject(InputEvent),
    /// The controlling machine's pointer has gone: stop watching for this machine's own input.
    Leave,
    /// Release every key and button injected.
    ReleaseAll,
    /// Fill the clipboard with a peer's copy, readable in these formats but served lazily: an
    /// app pasting it brings [`Event::PasteWanted`]. The change is mkc's own, so it is not
    /// reported back.
    OfferClipboard(Vec<String>),
    /// Read the clipboard in `format`, at most `limit` bytes, if it still holds the change
    /// reported as `token`, and answer with [`Event::ClipboardRead`].
    ReadClipboard {
        read: u32,
        token: u64,
        format: String,
        limit: usize,
    },
    /// Answer paste `paste` with `data`, or fail it with `None`.
    Paste { paste: u64, data: Option<Vec<u8>> },
    /// Report these key combinations, each held together, as [`Event::Hotkey`] with its
    /// position here, wherever the keyboard's focus is. Replaces the ones asked for before.
    Hotkeys(Vec<HotkeySpec>),
    /// The input desktop changed, as to the lock screen or an admin prompt: follow it. The
    /// Windows backend's own watcher sends this, never the engine.
    #[cfg(windows)]
    FollowDesktop,
    /// Look whether the monitors changed. The Windows backend's own watcher sends this.
    #[cfg(windows)]
    CheckMonitors,
    /// Input went where this process cannot follow, as to the lock screen or Ctrl+Alt+Del's
    /// screen, or the hooks missed some: end any capture, so the other machine releases what it
    /// holds. The Windows backend's own watchers send this.
    #[cfg(windows)]
    LostInput,
}

impl Command {
    /// A short name, for logs.
    pub fn name(&self) -> &'static str {
        match self {
            Command::Watch(_) => "watch",
            Command::Edges(_) => "edges",
            Command::Capture { .. } => "capture",
            Command::Uncapture { .. } => "uncapture",
            Command::Decline { .. } => "decline",
            Command::Enter { .. } => "enter",
            Command::Inject(_) => "inject",
            Command::Leave => "leave",
            Command::ReleaseAll => "release all",
            Command::OfferClipboard(_) => "offer clipboard",
            Command::ReadClipboard { .. } => "read clipboard",
            Command::Paste { .. } => "paste",
            Command::Hotkeys(_) => "hotkeys",
            #[cfg(windows)]
            Command::FollowDesktop => "follow desktop",
            #[cfg(windows)]
            Command::CheckMonitors => "check monitors",
            #[cfg(windows)]
            Command::LostInput => "lost input",
        }
    }
}

/// A hotkey for the desktop to report: what it does, for a desktop that shows that, and its keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySpec {
    pub description: String,
    pub keys: Vec<HidUsage>,
}

/// Merges motion that queued up behind `command` into one move, so injection catches up rather
/// than falling behind. The first command that is not motion waits in `next`.
pub fn coalesce(
    command: Command,
    commands: &mut UnboundedReceiver<Command>,
    next: &mut Option<Command>,
) -> Command {
    let Command::Inject(InputEvent::PointerMotion { mut dx, mut dy }) = command else {
        return command;
    };
    while let Ok(queued) = commands.try_recv() {
        match queued {
            Command::Inject(InputEvent::PointerMotion {
                dx: more_x,
                dy: more_y,
            }) => {
                dx += more_x;
                dy += more_y;
            }
            other => {
                *next = Some(other);
                break;
            }
        }
    }
    Command::Inject(InputEvent::PointerMotion { dx, dy })
}

/// What the desktop tells the engine.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The pointer reached a watched edge, at `fraction` along it.
    EdgeHit {
        edge: Edge,
        fraction: f32,
        locks: Option<Locks>,
    },
    /// Input captured while the pointer is on another machine.
    Input(InputEvent),
    /// The desktop ended a capture on its own.
    CaptureEnded,
    /// While another machine controls this one, its motion pushed against the outer `edge`, at
    /// `fraction` along it.
    PointerExit { edge: Edge, fraction: f32 },
    /// While another machine controls this one, this machine's own mouse moved: its user wants
    /// it back.
    LocalInput,
    /// Another app changed the clipboard, which can be read in `formats`: none when it holds
    /// nothing mkc shares, or something marked secret. `token` names the change for
    /// [`Command::ReadClipboard`].
    ClipboardChanged { token: u64, formats: Vec<String> },
    /// The answer to [`Command::ReadClipboard`] `read`: the data, or why there is none.
    ClipboardRead {
        read: u32,
        data: Result<Vec<u8>, String>,
    },
    /// An app pastes mkc's offer in `format`: answer with [`Command::Paste`].
    PasteWanted { paste: u64, format: String },
    /// The hotkey at this position in the last [`Command::Hotkeys`] was pressed.
    Hotkey(usize),
    /// The monitors changed, as when one is plugged in, unplugged or set to another
    /// resolution: edges and placement follow the new ones, given here as for `Hello`.
    Monitors(Vec<Monitor>),
    /// Something went wrong that the user should hear about.
    Problem(String),
    /// Something does not work on this desktop for as long as mkc runs, such as sending this
    /// machine's pointer when the desktop refused capture: `mkc status`, the settings window and
    /// the log say so.
    Limitation(String),
}

/// A running desktop backend. Closing the command channel stops it, once it has carried out
/// the commands already sent; `done` resolves then.
pub struct Platform {
    pub commands: UnboundedSender<Command>,
    pub events: UnboundedReceiver<Event>,
    /// The monitors, for this machine's `Hello`.
    pub monitors: Vec<Monitor>,
    pub done: tokio::sync::oneshot::Receiver<()>,
}

/// What the agent's options mean for the desktop.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The edges any peer sits beyond, which a sending machine must be able to watch.
    pub edges: Vec<Edge>,
    /// Never capture input here: this machine only receives.
    pub receive_only: bool,
    /// Follow input to the lock screen and admin prompts, as mkc may when it runs as the system
    /// account on Windows.
    pub follow_desktop: bool,
}

/// Whether this user's session is the one on screen; `None` when the system cannot say.
/// `system` is mkc run by the Windows service, whose service follows the screen's session
/// itself.
pub async fn session_in_use(system: bool) -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        let _ = system;
        mkc_platform_linux::seat::session_active().await
    }
    #[cfg(windows)]
    {
        if system {
            return None;
        }
        Some(mkc_platform_windows::security::session_in_use())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = system;
        None
    }
}

/// Whether this user's screen is locked; `None` when the system cannot say.
pub async fn screen_locked() -> Option<bool> {
    #[cfg(target_os = "linux")]
    return mkc_platform_linux::seat::screen_locked().await;
    #[cfg(windows)]
    return mkc_platform_windows::security::screen_locked();
    #[cfg(not(any(target_os = "linux", windows)))]
    None
}

/// Locks this user's screen.
pub async fn lock_screen() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    return mkc_platform_linux::seat::lock_screen().await;
    #[cfg(windows)]
    return mkc_platform_windows::security::lock_screen();
    #[cfg(not(any(target_os = "linux", windows)))]
    anyhow::bail!("mkc cannot lock this OS's screen")
}

/// Whether starting the desktop failed because the user refused a permission dialog, which
/// mkc should not show again by itself.
pub fn refused_by_user(err: &anyhow::Error) -> bool {
    #[cfg(target_os = "linux")]
    return mkc_platform_linux::portal::refused(err);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = err;
        false
    }
}

/// Starts this OS's desktop backend.
pub async fn start(options: &Options) -> anyhow::Result<Platform> {
    #[cfg(target_os = "linux")]
    return match this_linux_session() {
        LinuxSession::X11 => x11::start(options).await,
        // GNOME and KDE offer input portals; wlroots compositors offer protocols instead.
        LinuxSession::Wayland if mkc_platform_linux::wlr::Wlr::available() => {
            wlr::start(options).await
        }
        LinuxSession::Wayland => linux::start(options).await,
    };
    #[cfg(windows)]
    return windows::start(options).await;
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = options;
        anyhow::bail!("mkc has no desktop backend for this OS yet")
    }
}

/// Whether starting the desktop backend waits on the user's answer to a permission dialog, as
/// the portals of GNOME and KDE ask. A locked screen shows no such dialog.
pub fn asks_permission() -> bool {
    #[cfg(target_os = "linux")]
    return this_linux_session() == LinuxSession::Wayland
        && !mkc_platform_linux::wlr::Wlr::available();
    #[cfg(not(target_os = "linux"))]
    false
}

/// Cleans up after a start mkc gave up on: ends the permission dialogs it may have left open.
pub async fn abandon_start() {
    #[cfg(target_os = "linux")]
    if asks_permission() {
        // A portal that answers nothing must not hold mkc up as well.
        let closing = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            mkc_platform_linux::portal::close_all(),
        );
        match closing.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => crate::log(format!(
                "could not close the desktop's permission requests: {err:#}"
            )),
            Err(_) => crate::log("the desktop did not answer mkc's request to close its dialogs"),
        }
    }
}

/// The kind of graphical session mkc runs in.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinuxSession {
    Wayland,
    X11,
}

/// This session's kind, from its environment.
#[cfg(target_os = "linux")]
fn this_linux_session() -> LinuxSession {
    linux_session(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()),
        std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()),
    )
}

/// The session's kind, from `$XDG_SESSION_TYPE`, or else from which display variables are set.
/// A Wayland session that also runs XWayland sets both, and is Wayland.
#[cfg(target_os = "linux")]
fn linux_session(session_type: Option<&str>, wayland: bool, x11: bool) -> LinuxSession {
    match session_type {
        Some("x11") => LinuxSession::X11,
        Some("wayland") => LinuxSession::Wayland,
        _ if !wayland && x11 => LinuxSession::X11,
        _ => LinuxSession::Wayland,
    }
}

#[cfg(test)]
mod tests {
    use mkc_core::input::InputEvent;
    use tokio::sync::mpsc::unbounded_channel;

    use super::{Command, coalesce};

    fn motion(dx: f64, dy: f64) -> Command {
        Command::Inject(InputEvent::PointerMotion { dx, dy })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_session_type_picks_the_backend() {
        use super::{LinuxSession, linux_session};
        assert_eq!(linux_session(Some("x11"), false, true), LinuxSession::X11);
        // XWayland sets $DISPLAY in a Wayland session.
        assert_eq!(
            linux_session(Some("wayland"), true, true),
            LinuxSession::Wayland
        );
        assert_eq!(linux_session(None, true, true), LinuxSession::Wayland);
        assert_eq!(linux_session(None, false, true), LinuxSession::X11);
        assert_eq!(
            linux_session(Some("tty"), false, false),
            LinuxSession::Wayland
        );
    }

    #[test]
    fn queued_motion_merges_until_another_command() {
        let (sender, mut commands) = unbounded_channel();
        for command in [
            motion(2.0, 1.0),
            motion(3.0, -1.0),
            Command::ReleaseAll,
            motion(5.0, 0.0),
        ] {
            sender.send(command).unwrap();
        }
        let mut next = None;
        assert_eq!(
            coalesce(motion(1.0, 0.5), &mut commands, &mut next),
            motion(6.0, 0.5)
        );
        assert_eq!(next, Some(Command::ReleaseAll));
        // Other commands pass through untouched, and motion behind them stays queued.
        let mut next = None;
        assert_eq!(
            coalesce(Command::Leave, &mut commands, &mut next),
            Command::Leave
        );
        assert_eq!(next, None);
        assert_eq!(commands.try_recv().unwrap(), motion(5.0, 0.0));
    }
}

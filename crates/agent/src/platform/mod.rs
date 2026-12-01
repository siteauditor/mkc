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
    /// The input desktop changed, as to the lock screen or an admin prompt: follow it. The
    /// Windows backend's own watcher sends this, never the engine.
    #[cfg(windows)]
    FollowDesktop,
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
            #[cfg(windows)]
            Command::FollowDesktop => "follow desktop",
        }
    }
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
    /// Something went wrong that the user should hear about.
    Problem(String),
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

/// Starts this OS's desktop backend.
pub async fn start(options: &Options) -> anyhow::Result<Platform> {
    #[cfg(target_os = "linux")]
    return linux::start(options).await;
    #[cfg(windows)]
    return windows::start(options).await;
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = options;
        anyhow::bail!("mkc has no desktop backend for this OS yet")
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

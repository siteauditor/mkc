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
    /// Put text on the clipboard as mkc's own, so that its change is not sent back.
    WriteClipboard(String),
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
    /// Another app put this text on the clipboard.
    Clipboard(String),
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

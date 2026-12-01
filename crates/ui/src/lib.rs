//! mkc's settings window: Slint, in a process of its own, which asks the running agent for its
//! state once a second and sends it the user's changes over the same local channel as the CLI.
//!
//! Requests that take a while, pairing and starting mkc, run on threads of their own, so the
//! window keeps refreshing meanwhile; the buttons that would repeat them wait.
//!
//! The window is made with Slint under the Slint Royalty-free License, which asks for Slint's
//! About panel in the app: it is on the About tab.

mod layout;

slint::include_modules!();

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use mkc_agent::config::{Align, DEFAULT_RELEASE_KEYS, Paths, edge_name, parse_edge};
use mkc_agent::ipc::{self, Request, Response};
use mkc_agent::pairing::PairState;
use mkc_agent::status::{self, Status, keys_in_words, os_name};
use mkc_core::layout::Edge;
use mkc_core::tray::{Tone, icon_rgba};
use mkc_proto::message::Monitor;
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
    Weak,
};

/// The edges, in the order the window lists them.
const EDGES: [Edge; 4] = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];
/// The clipboard sizes the window offers, in MB.
const CLIPBOARD_SIZES: [u32; 5] = [4, 8, 16, 32, 64];
/// The release keys the window offers, besides the ones in use.
const RELEASE_PRESETS: [&[&str]; 4] = [
    &DEFAULT_RELEASE_KEYS,
    &["ControlRight", "ShiftRight"],
    &["ScrollLock"],
    &["Pause"],
];
/// The corners the window offers to keep from crossing, in pixels.
const CORNERS: [u32; 4] = [0, 10, 30, 60];
/// The pushes the window offers before crossing, in milliseconds.
const DELAYS: [u32; 4] = [0, 200, 400, 800];
/// The alignments, in the order the window lists them.
const ALIGNS: [Align; 4] = [Align::Stretch, Align::Start, Align::Center, Align::End];

/// The hotkeys the window offers, as W3C key codes held together.
const HOTKEY_PRESETS: [&[&str]; 5] = [
    &[],
    &["ScrollLock"],
    &["Pause"],
    &["ControlLeft", "ShiftLeft", "F12"],
    &["ControlLeft", "ShiftLeft", "F11"],
];

/// How long a note that something worked stays.
const OK_NOTE: Duration = Duration::from_secs(6);
/// How long a note that something failed stays, unless another action replaces it.
const ERROR_NOTE: Duration = Duration::from_secs(30);

/// Where a note goes: the tab of the action it is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Screens,
    Machines,
    Pair,
    Clipboard,
    Machine,
}

/// What the window asks the worker to do.
enum Order {
    /// A tile was dropped with its centre at (`x`, `y`) on the canvas.
    Drop {
        name: String,
        x: f32,
        y: f32,
    },
    SetEdge {
        name: String,
        edge: Edge,
        tab: Tab,
    },
    Forget {
        name: String,
    },
    ShowCode,
    StopCode,
    Join {
        key: String,
        address: String,
        code: String,
        edge: Edge,
    },
    Start,
    Retry,
    Clipboard {
        share: bool,
        size: usize,
    },
    Rename(String),
    Release(usize),
    Discovery(bool),
    OpenLog,
    OpenSettingsFile,
    PairAsAdmin,
    Canvas {
        width: f32,
        height: f32,
    },
    Lock(bool),
    SwitchTo(String),
    Align {
        name: String,
        index: usize,
    },
    Corner(usize),
    Delay(usize),
    LockTogether(bool),
    Hotkey {
        target: String,
        index: usize,
    },
    /// A slow request ended, with what to say in `tab`.
    Finished {
        tab: Tab,
        result: Result<String, String>,
    },
}

/// Opens the settings window, and returns when the user closes it.
pub fn run() -> Result<()> {
    // Wayland shows this name's desktop entry's icon, and groups the window with it.
    let _ = slint::set_xdg_app_id(mkc_platform_app_id());
    let window = SettingsWindow::new().context("opening the settings window")?;
    window.set_app_icon(icon());
    window.set_version(env!("CARGO_PKG_VERSION").into());
    window.set_agent_version(env!("CARGO_PKG_VERSION").into());
    let (orders, inbox) = mpsc::channel();
    wire(&window, &orders);
    let weak = window.as_weak();
    // The worker ends once the window, and with it every sender, is gone; the process ends then
    // anyway, so nobody waits for it.
    std::thread::spawn(move || work(&weak, &inbox, &orders));
    window.run().context("running the settings window")
}

/// The app ID the desktop knows mkc by.
fn mkc_platform_app_id() -> &'static str {
    "io.github.siteauditor.mkc"
}

/// Has each of the window's callbacks send the worker an order.
fn wire(window: &SettingsWindow, orders: &Sender<Order>) {
    let send = {
        let orders = orders.clone();
        move |order: Order| {
            let _ = orders.send(order);
        }
    };
    let sender = send.clone();
    window.on_drop_tile(move |name, x, y| {
        sender(Order::Drop {
            name: name.into(),
            x,
            y,
        });
    });
    let sender = send.clone();
    let weak = window.as_weak();
    window.on_set_edge(move |name, index| {
        let tab = match weak.upgrade() {
            Some(window) if window.get_tiles().iter().any(|tile| tile.name == name) => {
                // The arrow keys on a tile, or the list: either way the layout changes.
                Tab::Screens
            }
            _ => Tab::Machines,
        };
        if let Some(edge) = usize::try_from(index).ok().and_then(|i| EDGES.get(i)) {
            sender(Order::SetEdge {
                name: name.into(),
                edge: *edge,
                tab,
            });
        }
    });
    let sender = send.clone();
    window.on_forget(move |name| sender(Order::Forget { name: name.into() }));
    let sender = send.clone();
    window.on_show_code(move || sender(Order::ShowCode));
    let sender = send.clone();
    window.on_stop_code(move || sender(Order::StopCode));
    let sender = send.clone();
    window.on_join(move |key, code, side, address| {
        let edge = usize::try_from(side)
            .ok()
            .and_then(|i| EDGES.get(i))
            .copied()
            .unwrap_or(Edge::Right);
        sender(Order::Join {
            key: key.into(),
            address: address.trim().to_owned(),
            code: code.into(),
            edge,
        });
    });
    let sender = send.clone();
    window.on_set_clipboard(move |share, size| {
        sender(Order::Clipboard {
            share,
            size: usize::try_from(size).unwrap_or(0),
        });
    });
    let sender = send.clone();
    window.on_rename(move |name| sender(Order::Rename(name.trim().to_owned())));
    let sender = send.clone();
    window.on_set_release(move |index| {
        sender(Order::Release(usize::try_from(index).unwrap_or(0)));
    });
    let sender = send.clone();
    window.on_set_discovery(move |on| sender(Order::Discovery(on)));
    let sender = send.clone();
    window.on_open_log(move || sender(Order::OpenLog));
    let sender = send.clone();
    window.on_open_settings_file(move || sender(Order::OpenSettingsFile));
    let sender = send.clone();
    window.on_pair_as_admin(move || sender(Order::PairAsAdmin));
    let sender = send.clone();
    window.on_canvas_resized(move |width, height| sender(Order::Canvas { width, height }));
    let sender = send.clone();
    window.on_retry(move || sender(Order::Retry));
    let sender = send.clone();
    window.on_set_locked(move |on| sender(Order::Lock(on)));
    let sender = send.clone();
    window.on_switch_to(move |name| sender(Order::SwitchTo(name.into())));
    let sender = send.clone();
    window.on_set_align(move |name, index| {
        sender(Order::Align {
            name: name.into(),
            index: usize::try_from(index).unwrap_or(0),
        });
    });
    let sender = send.clone();
    window.on_set_corner(move |index| sender(Order::Corner(usize::try_from(index).unwrap_or(0))));
    let sender = send.clone();
    window.on_set_delay(move |index| sender(Order::Delay(usize::try_from(index).unwrap_or(0))));
    let sender = send.clone();
    window.on_set_lock_together(move |on| sender(Order::LockTogether(on)));
    let sender = send.clone();
    window.on_set_hotkey(move |target, index| {
        sender(Order::Hotkey {
            target: target.into(),
            index: usize::try_from(index).unwrap_or(0),
        });
    });
    window.on_start_mkc(move || send(Order::Start));
    window.on_code_ok(|code| code_ok(&code));
}

/// Whether `code` is six digits, give or take spaces and dashes.
fn code_ok(code: &str) -> bool {
    let mut digits = 0;
    for c in code.chars() {
        match c {
            '0'..='9' => digits += 1,
            ' ' | '-' => {}
            _ => return false,
        }
    }
    digits == 6
}

/// mkc's icon, as the tray shows it when connected.
fn icon() -> Image {
    const SIZE: u32 = 64;
    let pixels = icon_rgba(Tone::Connected, SIZE);
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &pixels, SIZE, SIZE,
    ))
}

/// What the worker keeps between refreshes.
#[derive(Default)]
struct Worker {
    /// Each tab's latest note, with when it came.
    notes: HashMap<Tab, (Note, Instant)>,
    /// A pairing in progress.
    busy: bool,
    canvas: (f32, f32),
    /// Peers' OS and monitors, as last seen while connected, by name: a tile keeps its shape
    /// while its machine is away.
    seen: HashMap<String, (String, Vec<Monitor>)>,
    /// The asks to come forward the window has seen, once it has seen any.
    raised: Option<u64>,
    /// The side the pairing form starts on, set once.
    side_set: bool,
    /// A pairing succeeded: the typed code is spent.
    clear_code: bool,
}

/// Carries out the window's orders, and refreshes the window from the agent once a second.
fn work(window: &Weak<SettingsWindow>, inbox: &Receiver<Order>, orders: &Sender<Order>) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let mut worker = Worker {
        canvas: layout::CANVAS,
        ..Worker::default()
    };
    let mut shown: Option<View> = None;
    loop {
        match inbox.recv_timeout(Duration::from_secs(1)) {
            Ok(order) => {
                let desk = shown.as_ref().map(|view| view.desk).unwrap_or_default();
                let tiles = shown
                    .as_ref()
                    .map(|view| view.tiles.clone())
                    .unwrap_or_default();
                runtime.block_on(carry_out(order, desk, &tiles, &mut worker, orders));
                // Whatever the order changed shows at once, in full.
                shown = None;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = Instant::now();
        worker.notes.retain(|_, (note, since)| {
            now.duration_since(*since) < if note.error { ERROR_NOTE } else { OK_NOTE }
        });
        let (status, pairing) = runtime.block_on(look());
        let raise = status.as_ref().is_some_and(|status| {
            let seen = worker.raised.replace(status.raise);
            seen.is_some_and(|seen| status.raise > seen)
        });
        let view = View::new(status.as_deref(), pairing, &mut worker);
        if shown.as_ref() != Some(&view) || raise {
            let next = view.clone();
            if window
                .upgrade_in_event_loop(move |window| {
                    next.show(&window);
                    if raise {
                        bring_forward(&window);
                    }
                })
                .is_err()
            {
                return;
            }
            shown = Some(view);
        }
    }
}

/// Brings the window to the front, as when it is asked for again while open.
fn bring_forward(window: &SettingsWindow) {
    use slint::winit_030::WinitWindowAccessor;
    window.window().with_winit_window(|winit| {
        winit.set_minimized(false);
        winit.focus_window();
    });
}

/// Asks the running agent; an error answer or no agent is an error.
async fn ask(request: Request) -> Result<Response> {
    match ipc::ask(&request).await? {
        Some(Response::Error { message }) => bail!("{message}"),
        Some(response) => Ok(response),
        None => bail!("mkc is not running"),
    }
}

/// Runs `request` on a thread of its own, and reports how it went in `tab`, as `describe` says.
fn in_background(
    orders: &Sender<Order>,
    tab: Tab,
    request: Request,
    describe: impl FnOnce(Response) -> String + Send + 'static,
) {
    let orders = orders.clone();
    std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(anyhow::Error::from)
            .and_then(|runtime| runtime.block_on(ask(request)))
            .map(describe)
            .map_err(|err| format!("{err:#}"));
        let _ = orders.send(Order::Finished { tab, result });
    });
}

impl Worker {
    fn note(&mut self, tab: Tab, result: Result<String, String>) {
        let note = match result {
            Ok(text) if text.is_empty() => {
                self.notes.remove(&tab);
                return;
            }
            Ok(text) => Note {
                text: text.into(),
                error: false,
            },
            Err(text) => Note {
                text: text.into(),
                error: true,
            },
        };
        self.notes.insert(tab, (note, Instant::now()));
    }

    fn note_for(&self, tab: Tab) -> Note {
        self.notes
            .get(&tab)
            .map(|(note, _)| note.clone())
            .unwrap_or_default()
    }
}

/// Does what the window asked, and notes how it went in the tab where it was asked.
async fn carry_out(
    order: Order,
    desk: layout::Rect,
    tiles: &[Tile],
    worker: &mut Worker,
    orders: &Sender<Order>,
) {
    let error = |err: anyhow::Error| format!("{err:#}");
    match order {
        Order::Drop { name, x, y } => {
            let edge = layout::edge_at(desk, (x, y));
            let moved = move_peer(&name, edge, tiles, desk).await;
            worker.note(Tab::Screens, moved.map_err(error));
        }
        Order::SetEdge { name, edge, tab } => {
            let moved = move_peer(&name, edge, tiles, desk).await;
            worker.note(tab, moved.map_err(error));
        }
        Order::Forget { name } => {
            let forgotten = ask(Request::PeerRemove { name: name.clone() })
                .await
                .map(|_| {
                    format!(
                        "{name} is forgotten. Forget this machine on {name} too, if you have not."
                    )
                });
            worker.note(Tab::Machines, forgotten.map_err(error));
        }
        Order::ShowCode => {
            let shown = ask(Request::PairOpen).await.map(|_| String::new());
            worker.note(Tab::Pair, shown.map_err(error));
        }
        Order::StopCode => {
            let stopped = ask(Request::PairClose).await.map(|_| String::new());
            worker.note(Tab::Pair, stopped.map_err(error));
        }
        Order::Join {
            key,
            address,
            code,
            edge,
        } => {
            worker.busy = true;
            worker.note(Tab::Pair, Ok(String::new()));
            let (fingerprint, address) = if address.is_empty() {
                (Some(key), None)
            } else {
                (None, Some(address))
            };
            let request = Request::PairJoin {
                fingerprint,
                address,
                code: code.chars().filter(char::is_ascii_digit).collect(),
                edge: edge_name(edge).to_owned(),
            };
            in_background(orders, Tab::Pair, request, |response| match response {
                Response::Pairing(PairState::Paired { name, os, edge }) => format!(
                    "Paired with {name} ({}), beyond the {edge} edge of this screen. Move the \
                     pointer past that edge to use it.",
                    os_name(&os)
                ),
                _ => String::new(),
            });
        }
        Order::Finished { tab, result } => {
            if tab == Tab::Pair {
                worker.busy = false;
                worker.clear_code = result.as_ref().is_ok_and(|text| !text.is_empty());
            }
            worker.note(tab, result);
        }
        Order::Clipboard { share, size } => {
            let max_mb = CLIPBOARD_SIZES.get(size).copied();
            let set = ask(Request::ClipboardSet {
                share: Some(share),
                max_mb,
            })
            .await
            .map(|_| String::new());
            worker.note(Tab::Clipboard, set.map_err(error));
        }
        Order::Rename(name) => {
            let renamed = ask(Request::SettingsSet {
                name: Some(name.clone()),
                release_keys: None,
                discovery: None,
                corner: None,
                delay_ms: None,
                lock_together: None,
            })
            .await
            .map(|_| format!("This machine is now called {name}."));
            worker.note(Tab::Machine, renamed.map_err(error));
        }
        Order::Release(index) => {
            let Some(keys) = RELEASE_PRESETS.get(index) else {
                return;
            };
            let keys: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
            let words = keys_in_words(&keys);
            let set = ask(Request::SettingsSet {
                name: None,
                release_keys: Some(keys),
                discovery: None,
                corner: None,
                delay_ms: None,
                lock_together: None,
            })
            .await
            .map(|_| format!("Holding {words} now brings the pointer back."));
            worker.note(Tab::Machine, set.map_err(error));
        }
        Order::Discovery(on) => {
            let set = ask(Request::SettingsSet {
                name: None,
                release_keys: None,
                discovery: Some(on),
                corner: None,
                delay_ms: None,
                lock_together: None,
            })
            .await
            .map(|_| String::new());
            worker.note(Tab::Machine, set.map_err(error));
        }
        Order::OpenLog => {
            let log = match ipc::ask(&Request::Status).await {
                Ok(Some(Response::Status(status))) => status.log,
                _ => None,
            };
            let opened = match log {
                Some(log) => open_file(Path::new(&log)),
                None => Err(anyhow::anyhow!("mkc writes no log file here")),
            };
            worker.note(Tab::Machine, opened.map(|()| String::new()).map_err(error));
        }
        Order::OpenSettingsFile => {
            let opened = Paths::current().and_then(|paths| open_file(&paths.config));
            worker.note(Tab::Machine, opened.map(|()| String::new()).map_err(error));
        }
        Order::PairAsAdmin => {
            let opened = pair_as_admin().map(|()| {
                "An administrator's settings window opens once Windows has asked.".to_owned()
            });
            worker.note(Tab::Pair, opened.map_err(error));
        }
        Order::Canvas { width, height } => {
            if width > 0.0 && height > 0.0 {
                worker.canvas = (width, height);
            }
        }
        Order::Lock(on) => {
            let set = ask(Request::Lock { on: Some(on) })
                .await
                .map(|_| String::new());
            worker.note(Tab::Screens, set.map_err(error));
        }
        Order::SwitchTo(name) => {
            let switched = ask(Request::SwitchTo { name: name.clone() })
                .await
                .map(|_| format!("The pointer is on {name}."));
            worker.note(Tab::Machines, switched.map_err(error));
        }
        Order::Align { name, index } => {
            let align = match ALIGNS.get(index) {
                Some(Align::Start) => "start",
                Some(Align::Center) => "center",
                Some(Align::End) => "end",
                _ => "stretch",
            };
            let set = ask(Request::PeerAlign {
                name,
                align: align.to_owned(),
            })
            .await
            .map(|_| String::new());
            worker.note(Tab::Machines, set.map_err(error));
        }
        Order::Corner(index) | Order::Delay(index) if index >= 4 => {}
        Order::Corner(index) => {
            let set = set_switching(Some(CORNERS[index]), None, None).await;
            worker.note(Tab::Machine, set.map_err(error));
        }
        Order::Delay(index) => {
            let set = set_switching(None, Some(DELAYS[index]), None).await;
            worker.note(Tab::Machine, set.map_err(error));
        }
        Order::LockTogether(on) => {
            let set = set_switching(None, None, Some(on)).await;
            worker.note(Tab::Machine, set.map_err(error));
        }
        Order::Hotkey { target, index } => {
            let Some(keys) = HOTKEY_PRESETS.get(index) else {
                return;
            };
            let keys: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
            let set = ask(Request::Hotkey { target, keys })
                .await
                .map(|_| String::new());
            worker.note(Tab::Machine, set.map_err(error));
        }
        Order::Retry => {
            let retried = ask(Request::Reload).await.map(|_| String::new());
            worker.note(Tab::Screens, retried.map_err(error));
        }
        Order::Start => {
            let orders = orders.clone();
            std::thread::spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|runtime| runtime.block_on(mkc_agent::install::start_user()))
                    .map(|_| String::new())
                    .map_err(|err| format!("{err:#}"));
                let _ = orders.send(Order::Finished {
                    tab: Tab::Screens,
                    result,
                });
            });
        }
    }
}

/// Changes how the pointer crosses.
async fn set_switching(
    corner: Option<u32>,
    delay_ms: Option<u32>,
    lock_together: Option<bool>,
) -> Result<String> {
    ask(Request::SettingsSet {
        name: None,
        release_keys: None,
        discovery: None,
        corner,
        delay_ms,
        lock_together,
    })
    .await
    .map(|_| String::new())
}

/// Moves the peer `name` beyond `edge`, and says what moved.
async fn move_peer(name: &str, edge: Edge, tiles: &[Tile], desk: layout::Rect) -> Result<String> {
    // Whoever is beyond `edge` now swaps places with `name`.
    let displaced = tiles
        .iter()
        .find(|tile| tile.name != name && layout::edge_at(desk, tile_center(tile)) == edge);
    ask(Request::PeerSetEdge {
        name: name.to_owned(),
        edge: edge_name(edge).to_owned(),
    })
    .await?;
    Ok(match displaced {
        Some(other) => format!("{name} and {} swapped places.", other.name),
        None => String::new(),
    })
}

fn tile_center(tile: &Tile) -> (f32, f32) {
    (tile.x + tile.width / 2.0, tile.y + tile.height / 2.0)
}

/// Opens `path` with the app the desktop has for it.
fn open_file(path: &Path) -> Result<()> {
    #[cfg(windows)]
    let mut command = {
        let mut command = std::process::Command::new(
            mkc_platform_windows::folders::system32()?.join("notepad.exe"),
        );
        command.arg(path);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(path);
        command
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("opening {}", path.display()))?;
    Ok(())
}

/// Opens an administrator's settings window, after Windows asks for consent.
fn pair_as_admin() -> Result<()> {
    #[cfg(windows)]
    {
        let executable = std::env::current_exe().context("finding this executable")?;
        mkc_platform_windows::security::run_elevated(&executable, "settings --window")
    }
    #[cfg(not(windows))]
    bail!("only mkc's Windows service needs an administrator to pair")
}

/// The agent's state and how pairing goes, or `None` when no agent answers.
async fn look() -> (Option<Box<Status>>, Option<PairState>) {
    let status = match ipc::ask(&Request::Status).await {
        Ok(Some(Response::Status(status))) => Some(status),
        _ => None,
    };
    let pairing = match ipc::ask(&Request::PairPoll).await {
        Ok(Some(Response::Pairing(state))) => Some(state),
        _ => None,
    };
    (status, pairing)
}

/// Everything the window shows, kept to skip refreshes that change nothing.
#[derive(Clone, Default, PartialEq)]
struct View {
    running: bool,
    tone: i32,
    state_text: String,
    machine: String,
    stopped: String,
    problems: Vec<SharedString>,
    agent_version: String,
    fingerprint: String,
    log: String,
    release_words: String,
    screens: Vec<Screen>,
    tiles: Vec<Tile>,
    machines: Vec<Machine>,
    neighbours: Vec<Neighbour>,
    code_machines: Vec<SharedString>,
    code_keys: Vec<SharedString>,
    pairing_code: String,
    pairing_countdown: String,
    side_labels: Vec<SharedString>,
    /// The side to start the pairing form on, the first time.
    side: Option<i32>,
    port: i32,
    busy: bool,
    desk: layout::Rect,
    clipboard_share: bool,
    clipboard_sizes: Vec<SharedString>,
    clipboard_size: i32,
    release_presets: Vec<SharedString>,
    release_index: i32,
    discovery: bool,
    locked: bool,
    corner_options: Vec<SharedString>,
    corner_index: i32,
    delay_options: Vec<SharedString>,
    delay_index: i32,
    lock_together: bool,
    lock_hotkeys: Vec<SharedString>,
    lock_hotkey: i32,
    next_hotkeys: Vec<SharedString>,
    next_hotkey: i32,
    service: bool,
    privileged: bool,
    notes: Vec<(Tab, Note)>,
    clear_code: bool,
}

impl View {
    fn new(status: Option<&Status>, pairing: Option<PairState>, worker: &mut Worker) -> Self {
        let mut view = Self {
            busy: worker.busy,
            clear_code: std::mem::take(&mut worker.clear_code),
            privileged: true,
            port: 24802,
            notes: [
                Tab::Screens,
                Tab::Machines,
                Tab::Pair,
                Tab::Clipboard,
                Tab::Machine,
            ]
            .into_iter()
            .map(|tab| (tab, worker.note_for(tab)))
            .collect(),
            ..Self::default()
        };
        let Some(status) = status else {
            return view;
        };
        view.running = true;
        view.service = status.system;
        view.privileged = status.privileged;
        view.port = i32::from(status.port);
        view.agent_version.clone_from(&status.version);
        view.machine.clone_from(&status.name);
        view.fingerprint.clone_from(&status.fingerprint);
        view.log = status.log.clone().unwrap_or_default();
        view.discovery = status.discovery;
        view.problems = status
            .problems
            .iter()
            .map(|problem| SharedString::from(capitalised(problem)))
            .collect();
        let release = keys_in_words(&status.release_keys);
        view.release_words = if status.receive_only {
            String::new()
        } else {
            release.clone()
        };
        let (tone, text) = match &status.stopped {
            Some(stopped) => {
                let reason = capitalised(&stopped.reason);
                view.stopped = match stopped.retry_in_s {
                    Some(seconds) => {
                        format!("{reason}. mkc tries again in {seconds} s, or now with Try again.")
                    }
                    None => format!("{reason}. Try again asks once more."),
                };
                status::stopped_summary(stopped)
            }
            None if status.starting => (
                Tone::Starting,
                "Starting: the desktop may be asking for permission".to_owned(),
            ),
            None => status::summary(&status.pointer, &status.peers, ""),
        };
        view.tone = match tone {
            Tone::Alone => 0,
            Tone::Connected => 1,
            Tone::Away => 2,
            Tone::Starting => 3,
            Tone::Problem => 4,
        };
        // The tray points to this window; the window points to its own tab.
        view.state_text = if status.peers.is_empty() && status.stopped.is_none() {
            "No machine paired yet: pair one on the Pair tab".to_owned()
        } else {
            text
        };

        // Peers keep the shape they had while connected.
        for peer in &status.peers {
            if peer.connected {
                worker.seen.insert(
                    peer.name.clone(),
                    (peer.os.clone().unwrap_or_default(), peer.monitors.clone()),
                );
            }
        }
        let peers: Vec<(String, Edge, Vec<Monitor>)> = status
            .peers
            .iter()
            .filter_map(|peer| {
                let edge = parse_edge(&peer.edge).ok()?;
                let monitors = worker
                    .seen
                    .get(&peer.name)
                    .map(|(_, monitors)| monitors.clone())
                    .unwrap_or_default();
                Some((peer.name.clone(), edge, monitors))
            })
            .collect();
        let placed = layout::place(&status.monitors, &peers, worker.canvas);
        view.desk = placed.desk;
        let biggest = placed
            .screens
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| (a.0.width * a.0.height).total_cmp(&(b.0.width * b.0.height)))
            .map(|(index, _)| index);
        view.screens = placed
            .screens
            .into_iter()
            .enumerate()
            .map(|(index, (rect, label))| Screen {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
                label: if Some(index) == biggest {
                    format!("This computer\n{label}").into()
                } else {
                    label.into()
                },
            })
            .collect();
        for peer in &status.peers {
            let os = peer
                .os
                .clone()
                .or_else(|| worker.seen.get(&peer.name).map(|(os, _)| os.clone()))
                .unwrap_or_default();
            if let Some((_, rect)) = placed.tiles.iter().find(|(name, _)| *name == peer.name) {
                view.tiles.push(Tile {
                    name: peer.name.clone().into(),
                    detail: if peer.connected {
                        "connected"
                    } else {
                        "not connected"
                    }
                    .into(),
                    connected: peer.connected,
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                });
            }
            let detail = match (peer.connected, peer.round_trip_ms) {
                (true, Some(ms)) => format!("Connected, {ms:.1} ms round trip"),
                (true, None) => "Connected".to_owned(),
                (false, _) => "Not connected".to_owned(),
            };
            view.machines.push(Machine {
                name: peer.name.clone().into(),
                os: if os.is_empty() {
                    SharedString::new()
                } else {
                    os_name(&os).into()
                },
                edge_index: parse_edge(&peer.edge)
                    .ok()
                    .and_then(|edge| EDGES.iter().position(|known| *known == edge))
                    .and_then(|index| i32::try_from(index).ok())
                    .unwrap_or(0),
                detail: detail.into(),
                connected: peer.connected,
                problem: peer.problem.clone().unwrap_or_default().into(),
                align_index: status
                    .aligns
                    .iter()
                    .find(|(name, _)| *name == peer.name)
                    .and_then(|(_, align)| ALIGNS.iter().position(|known| known == align))
                    .and_then(|index| i32::try_from(index).ok())
                    .unwrap_or(0),
            });
        }
        for machine in &status.nearby {
            if machine.pairing {
                view.code_machines
                    .push(format!("{} ({})", machine.name, os_name(&machine.os)).into());
                view.code_keys.push(machine.fingerprint.clone().into());
            }
            if machine.paired_as.is_none() {
                let mut detail = os_name(&machine.os).to_owned();
                if let Some(address) = lan_address(&machine.addresses) {
                    detail.push_str(&format!(" · {address}"));
                }
                if machine.pairing {
                    detail.push_str(" · showing a pairing code");
                }
                view.neighbours.push(Neighbour {
                    name: machine.name.clone().into(),
                    detail: detail.into(),
                });
            }
        }
        // Each side says who is there already; the form starts on a free one.
        let taken = |edge: Edge| {
            status
                .peers
                .iter()
                .find(|peer| parse_edge(&peer.edge).is_ok_and(|known| known == edge))
                .map(|peer| peer.name.clone())
        };
        view.side_labels = EDGES
            .iter()
            .map(|edge| {
                let name = capitalised(edge_name(*edge));
                match taken(*edge) {
                    Some(peer) => format!("{name} ({peer} is there)").into(),
                    None => name.into(),
                }
            })
            .collect();
        if !worker.side_set {
            worker.side_set = true;
            let free = [Edge::Right, Edge::Left, Edge::Top, Edge::Bottom]
                .into_iter()
                .find(|edge| taken(*edge).is_none())
                .unwrap_or(Edge::Right);
            view.side = EDGES
                .iter()
                .position(|edge| *edge == free)
                .and_then(|index| i32::try_from(index).ok());
        }
        match pairing {
            Some(PairState::Waiting { seconds_left, code }) => {
                view.pairing_code = code;
                view.pairing_countdown =
                    format!("{}:{:02} left.", seconds_left / 60, seconds_left % 60);
            }
            Some(PairState::Paired { name, os, edge }) => {
                if !worker.notes.contains_key(&Tab::Pair) {
                    worker.note(
                        Tab::Pair,
                        Ok(format!(
                            "Paired with {name} ({}), beyond the {edge} edge of this screen.",
                            os_name(&os)
                        )),
                    );
                }
            }
            Some(PairState::Failed { reason }) => {
                if !worker.notes.contains_key(&Tab::Pair) {
                    worker.note(Tab::Pair, Err(format!("Pairing failed: {reason}")));
                }
            }
            Some(PairState::Expired) => {
                if !worker.notes.contains_key(&Tab::Pair) {
                    worker.note(Tab::Pair, Err("The code expired unused.".to_owned()));
                }
            }
            Some(PairState::Idle) | None => {}
        }
        view.notes = [
            Tab::Screens,
            Tab::Machines,
            Tab::Pair,
            Tab::Clipboard,
            Tab::Machine,
        ]
        .into_iter()
        .map(|tab| (tab, worker.note_for(tab)))
        .collect();

        view.clipboard_share = status.clipboard.share;
        let mut sizes: Vec<u32> = CLIPBOARD_SIZES.to_vec();
        if !sizes.contains(&status.clipboard.max_mb) {
            sizes.push(status.clipboard.max_mb);
            sizes.sort_unstable();
        }
        view.clipboard_sizes = sizes
            .iter()
            .map(|mb| SharedString::from(format!("{mb} MB")))
            .collect();
        view.clipboard_size = sizes
            .iter()
            .position(|mb| *mb == status.clipboard.max_mb)
            .and_then(|index| i32::try_from(index).ok())
            .unwrap_or(0);
        view.locked = status.locked;
        view.lock_together = status.lock_together;
        (view.corner_options, view.corner_index) =
            choices(&CORNERS, status.corner, |pixels| match pixels {
                0 => "Off".to_owned(),
                pixels => format!("{pixels} pixels"),
            });
        (view.delay_options, view.delay_index) = choices(&DELAYS, status.delay_ms, |ms| match ms {
            0 => "At once".to_owned(),
            ms => format!("{:.1} s", f64::from(ms) / 1000.0),
        });
        (view.lock_hotkeys, view.lock_hotkey) = hotkey_choices(&status.hotkeys.lock);
        (view.next_hotkeys, view.next_hotkey) = hotkey_choices(&status.hotkeys.next);
        view.release_presets = RELEASE_PRESETS
            .iter()
            .map(|keys| {
                let keys: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
                SharedString::from(keys_in_words(&keys))
            })
            .collect();
        view.release_index = RELEASE_PRESETS
            .iter()
            .position(|keys| {
                keys.iter()
                    .copied()
                    .eq(status.release_keys.iter().map(String::as_str))
            })
            .and_then(|index| i32::try_from(index).ok())
            .unwrap_or_else(|| {
                // Keys set by hand: listed first, as they are.
                view.release_presets
                    .insert(0, format!("{release} (as set)").into());
                0
            });
        view
    }

    fn show(self, window: &SettingsWindow) {
        window.set_running(self.running);
        window.set_tone(self.tone);
        window.set_state_text(self.state_text.into());
        window.set_machine_name(self.machine.into());
        window.set_stopped(self.stopped.into());
        set_list(window.get_problems(), self.problems, |model| {
            window.set_problems(model);
        });
        if !self.agent_version.is_empty() {
            window.set_agent_version(self.agent_version.into());
        }
        window.set_fingerprint(self.fingerprint.into());
        window.set_log_path(self.log.into());
        window.set_release_words(self.release_words.into());
        if let Some(model) = sync(&window.get_screens(), self.screens) {
            window.set_screens(model);
        }
        window.set_desk_x(self.desk.x);
        window.set_desk_y(self.desk.y);
        window.set_desk_width(self.desk.width);
        window.set_desk_height(self.desk.height);
        if let Some(model) = sync(&window.get_tiles(), self.tiles) {
            window.set_tiles(model);
        }
        // The rows' side lists show the model's side only when made anew: a list the user
        // picked from keeps its pick otherwise.
        window.set_machines(ModelRc::new(VecModel::from(self.machines)));
        if let Some(model) = sync(&window.get_neighbours(), self.neighbours) {
            window.set_neighbours(model);
        }
        // The machine chosen to pair with stays chosen by its key as the list changes.
        let chosen = window.get_chosen_key();
        let index = self
            .code_keys
            .iter()
            .position(|key| *key == chosen)
            .or_else(|| (self.code_keys.len() == 1).then_some(0));
        set_list(window.get_code_machines(), self.code_machines, |model| {
            window.set_code_machines(model);
        });
        match index {
            Some(index) => {
                window.set_chosen_key(self.code_keys[index].clone());
                window.set_chosen_index(i32::try_from(index).unwrap_or(-1));
            }
            None => {
                window.set_chosen_key(SharedString::new());
                window.set_chosen_index(-1);
            }
        }
        set_list(window.get_code_keys(), self.code_keys, |model| {
            window.set_code_keys(model);
        });
        window.set_pairing_code(self.pairing_code.into());
        window.set_pairing_countdown(self.pairing_countdown.into());
        set_list(window.get_side_labels(), self.side_labels, |model| {
            window.set_side_labels(model);
        });
        if let Some(side) = self.side {
            window.set_side_index(side);
        }
        window.set_port(self.port);
        window.set_busy(self.busy);
        if self.clear_code {
            window.set_typed_code(SharedString::new());
        }
        window.set_service(self.service);
        window.set_privileged(self.privileged);
        for (tab, note) in self.notes {
            match tab {
                Tab::Screens => window.set_screens_note(note),
                Tab::Machines => window.set_machines_note(note),
                Tab::Pair => window.set_pair_note(note),
                Tab::Clipboard => window.set_clipboard_note(note),
                Tab::Machine => window.set_machine_note(note),
            }
        }
        if self.running {
            window.set_clipboard_share(self.clipboard_share);
            set_list(
                window.get_clipboard_sizes(),
                self.clipboard_sizes,
                |model| {
                    window.set_clipboard_sizes(model);
                },
            );
            window.set_clipboard_size_index(self.clipboard_size);
            set_list(
                window.get_release_presets(),
                self.release_presets,
                |model| {
                    window.set_release_presets(model);
                },
            );
            window.set_release_index(self.release_index);
            window.set_discovery(self.discovery);
            window.set_locked(self.locked);
            window.set_lock_together(self.lock_together);
            set_list(window.get_corner_options(), self.corner_options, |model| {
                window.set_corner_options(model);
            });
            window.set_corner_index(self.corner_index);
            set_list(window.get_delay_options(), self.delay_options, |model| {
                window.set_delay_options(model);
            });
            window.set_delay_index(self.delay_index);
            set_list(window.get_lock_hotkeys(), self.lock_hotkeys, |model| {
                window.set_lock_hotkeys(model);
            });
            window.set_lock_hotkey_index(self.lock_hotkey);
            set_list(window.get_next_hotkeys(), self.next_hotkeys, |model| {
                window.set_next_hotkeys(model);
            });
            window.set_next_hotkey_index(self.next_hotkey);
        }
    }
}

/// The address a person would recognise a machine by: a home or office network's, rather than
/// loopback or a container bridge's.
fn lan_address(addresses: &[String]) -> Option<&String> {
    let rank = |address: &String| {
        if address.starts_with("192.168.") {
            0
        } else if address.starts_with("10.") {
            1
        } else if address.starts_with("127.") {
            3
        } else {
            2
        }
    };
    addresses.iter().min_by_key(|address| rank(address))
}

/// The window's hotkey choices, with `current` added if it is not one of them, and which is
/// current.
fn hotkey_choices(current: &[String]) -> (Vec<SharedString>, i32) {
    let mut names: Vec<SharedString> = HOTKEY_PRESETS
        .iter()
        .map(|keys| {
            if keys.is_empty() {
                "None".into()
            } else {
                let keys: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
                keys_in_words(&keys).into()
            }
        })
        .collect();
    let index = HOTKEY_PRESETS
        .iter()
        .position(|keys| keys.iter().copied().eq(current.iter().map(String::as_str)))
        .unwrap_or_else(|| {
            names.push(format!("{} (as set)", keys_in_words(current)).into());
            names.len() - 1
        });
    (names, i32::try_from(index).unwrap_or(0))
}

/// The window's choices among `offered`, with `current` added if it is not one of them, and
/// which is current.
fn choices(
    offered: &[u32],
    current: u32,
    name: impl Fn(u32) -> String,
) -> (Vec<SharedString>, i32) {
    let mut names: Vec<SharedString> = offered.iter().map(|value| name(*value).into()).collect();
    let index = match offered.iter().position(|value| *value == current) {
        Some(index) => index,
        None => {
            names.push(format!("{} (as set)", name(current)).into());
            names.len() - 1
        }
    };
    (names, i32::try_from(index).unwrap_or(0))
}

fn capitalised(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Sets a plain list on the window when it differs from the one shown.
fn set_list<T: Clone + PartialEq + 'static>(
    shown: ModelRc<T>,
    rows: Vec<T>,
    set: impl FnOnce(ModelRc<T>),
) {
    if !shown.iter().eq(rows.iter().cloned()) {
        set(ModelRc::new(VecModel::from(rows)));
    }
}

/// Brings a list the window shows to `rows`, changing only the rows that differ. Replacing a
/// list re-creates every row, which drops what the user is doing with one: a tile mid-drag
/// would jump back. A new model is returned only the first time, to set on the window.
fn sync<T: Clone + PartialEq + 'static>(model: &ModelRc<T>, rows: Vec<T>) -> Option<ModelRc<T>> {
    let Some(shown) = model.as_any().downcast_ref::<VecModel<T>>() else {
        return Some(ModelRc::new(VecModel::from(rows)));
    };
    if shown.row_count() == rows.len() {
        for (index, row) in rows.into_iter().enumerate() {
            if shown.row_data(index).as_ref() != Some(&row) {
                shown.set_row_data(index, row);
            }
        }
    } else {
        shown.set_vec(rows);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{capitalised, code_ok};

    #[test]
    fn codes_are_six_digits() {
        assert!(code_ok("482913"));
        assert!(code_ok("482 913"));
        assert!(code_ok("482-913"));
        assert!(!code_ok("48291"));
        assert!(!code_ok("4829133"));
        assert!(!code_ok("48291a"));
        assert_eq!(capitalised("right"), "Right");
    }
}

//! mkc's settings window: Slint, in a process of its own, which asks the running agent for its
//! state once a second and sends it the user's changes over the same local channel as the CLI.
//!
//! The window is made with Slint under the Slint Royalty-free License, which asks for Slint's
//! About panel in the app: it is on the About tab.

mod layout;

slint::include_modules!();

use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use mkc_agent::config::{edge_name, parse_edge};
use mkc_agent::ipc::{self, Request, Response};
use mkc_agent::pairing::PairState;
use mkc_agent::status::{self, Status};
use mkc_core::tray::{Tone, icon_rgba};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
    Weak,
};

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
        edge: String,
    },
    Forget {
        name: String,
    },
    ShowCode,
    StopCode,
    Join {
        key: String,
        code: String,
        edge: String,
    },
    Start,
    Clipboard {
        share: bool,
        max_mb: u32,
    },
}

/// Opens the settings window, and returns when the user closes it.
pub fn run() -> Result<()> {
    let window = SettingsWindow::new().context("opening the settings window")?;
    window.set_app_icon(icon());
    window.set_version(env!("CARGO_PKG_VERSION").into());
    let (orders, inbox) = mpsc::channel();
    let send = move |order: Order| {
        let _ = orders.send(order);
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
    window.on_set_edge(move |name, edge| {
        sender(Order::SetEdge {
            name: name.into(),
            edge: edge.into(),
        });
    });
    let sender = send.clone();
    window.on_forget(move |name| sender(Order::Forget { name: name.into() }));
    let sender = send.clone();
    window.on_show_code(move || sender(Order::ShowCode));
    let sender = send.clone();
    window.on_stop_code(move || sender(Order::StopCode));
    let sender = send.clone();
    window.on_join(move |key, code, edge| {
        sender(Order::Join {
            key: key.into(),
            code: code.into(),
            edge: edge.into(),
        });
    });
    let sender = send.clone();
    window.on_set_clipboard(move |share, max_mb| {
        sender(Order::Clipboard {
            share,
            max_mb: u32::try_from(max_mb).unwrap_or(1),
        });
    });
    window.on_start_mkc(move || send(Order::Start));
    let weak = window.as_weak();
    // The worker ends once the window, and with it every sender, is gone; the process ends then
    // anyway, so nobody waits for it.
    std::thread::spawn(move || work(&weak, &inbox));
    window.run().context("running the settings window")
}

/// mkc's icon, as the tray shows it when connected.
fn icon() -> Image {
    const SIZE: u32 = 64;
    let pixels = icon_rgba(Tone::Connected, SIZE);
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &pixels, SIZE, SIZE,
    ))
}

/// Carries out the window's orders, and refreshes the window from the agent once a second.
fn work(window: &Weak<SettingsWindow>, inbox: &Receiver<Order>) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let mut shown: Option<View> = None;
    let mut message = String::new();
    loop {
        match inbox.recv_timeout(Duration::from_secs(1)) {
            Ok(order) => {
                let desk = shown.as_ref().map(|view| view.desk).unwrap_or_default();
                message = runtime.block_on(carry_out(order, desk, window));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let view = runtime.block_on(look(&message));
        if shown.as_ref() != Some(&view) {
            let next = view.clone();
            if window
                .upgrade_in_event_loop(move |window| next.show(&window))
                .is_err()
            {
                return;
            }
            shown = Some(view);
        }
    }
}

/// Asks the running agent; an error answer or no agent is an error.
async fn ask(request: Request) -> Result<Response> {
    match ipc::ask(&request).await? {
        Some(Response::Error { message }) => bail!("{message}"),
        Some(response) => Ok(response),
        None => bail!("mkc is not running"),
    }
}

/// Does what the window asked, and says how it went, if there is anything to say.
async fn carry_out(order: Order, desk: layout::Rect, window: &Weak<SettingsWindow>) -> String {
    let done = match order {
        Order::Drop { name, x, y } => {
            let edge = edge_name(layout::edge_at(desk, (x, y))).to_owned();
            ask(Request::PeerSetEdge { name, edge })
                .await
                .map(|_| String::new())
        }
        Order::SetEdge { name, edge } => ask(Request::PeerSetEdge { name, edge })
            .await
            .map(|_| String::new()),
        Order::Forget { name } => ask(Request::PeerRemove { name: name.clone() })
            .await
            .map(|_| format!("{name} is no longer paired with this machine.")),
        Order::ShowCode => ask(Request::PairOpen).await.map(|_| String::new()),
        Order::StopCode => ask(Request::PairClose).await.map(|_| String::new()),
        Order::Join { key, code, edge } => {
            let _ = window.upgrade_in_event_loop(|window| {
                window.set_pairing_note("Pairing…".into());
            });
            let request = Request::PairJoin {
                fingerprint: Some(key),
                address: None,
                code,
                edge,
            };
            match ask(request).await {
                Ok(Response::Pairing(PairState::Paired { name, os, edge })) => Ok(format!(
                    "Paired with {name} ({os}), beyond the {edge} edge of this screen."
                )),
                Ok(_) => Ok(String::new()),
                Err(err) => Err(err),
            }
        }
        Order::Clipboard { share, max_mb } => ask(Request::ClipboardSet {
            share: Some(share),
            max_mb: Some(max_mb),
        })
        .await
        .map(|_| String::new()),
        Order::Start => match mkc_agent::install::start_user().await {
            Ok(true) => Ok("mkc is starting.".to_owned()),
            Ok(false) => Ok(String::new()),
            Err(err) => Err(err),
        },
    };
    done.unwrap_or_else(|err| format!("{err:#}"))
}

/// The agent's state, with `message`, as the window shows it.
async fn look(message: &str) -> View {
    let status = match ipc::ask(&Request::Status).await {
        Ok(Some(Response::Status(status))) => Some(status),
        _ => None,
    };
    let pairing = match ipc::ask(&Request::PairPoll).await {
        Ok(Some(Response::Pairing(state))) => Some(state),
        _ => None,
    };
    View::new(status.as_ref(), pairing, message)
}

/// Everything the window shows, kept to skip refreshes that change nothing.
#[derive(Clone, Default, PartialEq)]
struct View {
    running: bool,
    summary: String,
    machine: String,
    fingerprint: String,
    screens: Vec<Screen>,
    tiles: Vec<Tile>,
    machines: Vec<Machine>,
    neighbours: Vec<Neighbour>,
    code_machines: Vec<SharedString>,
    code_keys: Vec<SharedString>,
    pairing_code: String,
    pairing_note: String,
    message: String,
    desk: layout::Rect,
    clipboard_share: bool,
    clipboard_max_mb: i32,
    service: bool,
}

impl View {
    fn new(status: Option<&Status>, pairing: Option<PairState>, message: &str) -> Self {
        let mut view = Self {
            message: message.to_owned(),
            ..Self::default()
        };
        let Some(status) = status else {
            return view;
        };
        view.running = true;
        view.service = status.system;
        view.clipboard_share = status.clipboard.share;
        view.clipboard_max_mb = i32::try_from(status.clipboard.max_mb).unwrap_or(i32::MAX);
        view.machine.clone_from(&status.name);
        view.fingerprint.clone_from(&status.fingerprint);
        view.summary = if status.starting {
            "Starting: the desktop may be asking for permission".to_owned()
        } else {
            status::summary(&status.pointer, &status.peers).1
        };

        let peers: Vec<(String, mkc_core::layout::Edge, Vec<_>)> = status
            .peers
            .iter()
            .filter_map(|peer| {
                let edge = parse_edge(&peer.edge).ok()?;
                Some((peer.name.clone(), edge, peer.monitors.clone()))
            })
            .collect();
        let placed = layout::place(&status.monitors, &peers, layout::CANVAS);
        view.desk = placed.desk;
        view.screens = placed
            .screens
            .into_iter()
            .map(|(rect, label)| Screen {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
                label: label.into(),
            })
            .collect();
        for peer in &status.peers {
            let detail = match (peer.connected, peer.round_trip_ms) {
                (true, Some(ms)) => format!("connected, {ms:.1} ms"),
                (true, None) => "connected".to_owned(),
                (false, _) => "not connected".to_owned(),
            };
            if let Some((_, rect)) = placed.tiles.iter().find(|(name, _)| *name == peer.name) {
                view.tiles.push(Tile {
                    name: peer.name.clone().into(),
                    detail: detail.clone().into(),
                    connected: peer.connected,
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                });
            }
            view.machines.push(Machine {
                name: peer.name.clone().into(),
                os: peer.os.clone().unwrap_or_default().into(),
                edge: peer.edge.clone().into(),
                detail: detail.into(),
                connected: peer.connected,
            });
        }
        for machine in &status.nearby {
            if machine.pairing {
                view.code_machines.push(machine.name.clone().into());
                view.code_keys.push(machine.fingerprint.clone().into());
            }
            if machine.paired_as.is_none() {
                view.neighbours.push(Neighbour {
                    name: machine.name.clone().into(),
                    os: machine.os.clone().into(),
                    address: machine.addresses.join(", ").into(),
                    pairing: machine.pairing,
                });
            }
        }
        match pairing {
            Some(PairState::Waiting { seconds_left, code }) => {
                view.pairing_code = code;
                view.pairing_note = format!(
                    "Waiting for the other machine: {}:{:02} left.",
                    seconds_left / 60,
                    seconds_left % 60
                );
            }
            Some(PairState::Paired { name, os, edge }) => {
                view.pairing_note =
                    format!("Paired with {name} ({os}), beyond the {edge} edge of this screen.");
            }
            Some(PairState::Failed { reason }) => {
                view.pairing_note = format!("Pairing failed: {reason}");
            }
            Some(PairState::Expired) => view.pairing_note = "The code expired unused.".to_owned(),
            Some(PairState::Idle) | None => {}
        }
        view
    }

    fn show(self, window: &SettingsWindow) {
        window.set_running(self.running);
        window.set_summary(self.summary.into());
        window.set_machine_name(self.machine.into());
        window.set_fingerprint(self.fingerprint.into());
        if let Some(model) = sync(&window.get_screens(), self.screens) {
            window.set_screens(model);
        }
        if let Some(model) = sync(&window.get_tiles(), self.tiles) {
            window.set_tiles(model);
        }
        if let Some(model) = sync(&window.get_machines(), self.machines) {
            window.set_machines(model);
        }
        if let Some(model) = sync(&window.get_neighbours(), self.neighbours) {
            window.set_neighbours(model);
        }
        if let Some(model) = sync(&window.get_code_machines(), self.code_machines) {
            window.set_code_machines(model);
        }
        if let Some(model) = sync(&window.get_code_keys(), self.code_keys) {
            window.set_code_keys(model);
        }
        window.set_pairing_code(self.pairing_code.into());
        window.set_pairing_note(self.pairing_note.into());
        window.set_message(self.message.into());
        window.set_service(self.service);
        if self.running {
            window.set_clipboard_share(self.clipboard_share);
            window.set_clipboard_max_mb(self.clipboard_max_mb);
        }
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

//! The Linux desktop through the portals GNOME and KDE offer. A RemoteDesktop session injects
//! input through libei and shares the clipboard; an InputCapture session captures input at the
//! edges that lead to peers.
//!
//! One thread owns both sessions and carries out the engine's commands in order. While another
//! machine controls this one, mkc places the pointer with absolute motion inside the monitors the
//! compositor reports, so it always knows where the pointer is and when it reaches an edge.
//!
//! On GNOME 50 the capture session asks for consent at every start (InputCapture version 1).
//! `mkc run --receive-only` skips it on a machine that never sends.

use std::collections::HashMap;
use std::future::{Future, pending};
use std::pin::Pin;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use futures_util::stream::FuturesUnordered;
use futures_util::{Stream, StreamExt};
use mkc_core::clipboard::uris;
use mkc_core::input::{Held, InputEvent};
use mkc_core::layout::{Desktop, Edge, Rect, Travel, step_inside};
use mkc_platform_linux::desktop_entry;
use mkc_platform_linux::ei::{DeviceCapability, EiReceiver, EiSender, Received};
use mkc_platform_linux::idle::IdleMonitor;
use mkc_platform_linux::idle_watch::IdleWatch;
use mkc_platform_linux::portal::capture::{Activation, CaptureSession, Interruption, inside_from};
use mkc_platform_linux::portal::clipboard::{self, OwnerChange, SessionClipboard};
use mkc_platform_linux::portal::remote_desktop::RemoteDesktopSession;
use mkc_platform_linux::portal::shortcuts::{Shortcuts, Wanted};
use mkc_proto::HidUsage;
use mkc_proto::message::{Monitor, format};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

use super::{Command, Event, HotkeySpec, Options, Platform, coalesce};

/// How often to handle libei server events while mkc sends nothing.
const PUMP_INTERVAL: Duration = Duration::from_millis(500);
/// How often to look for this machine's own input while another machine controls it.
const IDLE_POLL: Duration = Duration::from_millis(100);
/// Local input counts only once mkc has injected nothing for this long...
const LOCAL_GRACE: Duration = Duration::from_millis(250);
/// ...and only when it is at least this much more recent than mkc's last injection.
const LOCAL_MARGIN: Duration = Duration::from_millis(50);
/// Input quieter than this counts as idle to a compositor that reports idleness, as KDE does.
const LOCAL_QUIET_MS: u32 = 200;
/// The most captured events kept while a capture starts.
const EARLY_EVENTS: usize = 512;
/// A command that takes longer than this is reported, to find lag.
const SLOW_COMMAND: Duration = Duration::from_millis(30);

pub async fn start(options: &Options) -> Result<Platform> {
    // The portals accept mkc's app ID only once its desktop entry exists.
    if !desktop_entry::is_installed() {
        let executable = std::env::current_exe().context("finding this executable")?;
        desktop_entry::install(&executable)?;
    }
    // ashpd keeps one D-Bus connection for the whole process, served by a task on the runtime
    // that opens it. Opened on the desktop thread's runtime below, it would end with that
    // thread when the desktop ends mkc's session, and every later start would wait on the
    // portal forever. Open it here, on the agent's runtime, which lasts.
    mkc_platform_linux::portal::connect().await?;
    let (events, event_rx) = mpsc::unbounded_channel();
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (ready_tx, ready) = oneshot::channel();
    let (done_tx, done) = oneshot::channel();
    let options = options.clone();
    // libei's Rust bindings are not Send, so the backend runs on a thread of its own, on a
    // single-threaded runtime; the channels to the engine work across runtimes.
    std::thread::Builder::new()
        .name("mkc-desktop".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(run(options, command_rx, events, ready_tx)),
                Err(err) => {
                    let _ =
                        ready_tx.send(Err(anyhow::Error::from(err).context("starting a runtime")));
                }
            }
            let _ = done_tx.send(());
        })
        .context("starting the desktop thread")?;
    let monitors = ready.await.context("the desktop task stopped")??;
    Ok(Platform {
        commands,
        events: event_rx,
        monitors,
        done,
    })
}

type Boxed<'a, T> = Pin<Box<dyn Stream<Item = T> + Send + 'a>>;

/// Clipboard work that waits on another app, run beside the commands so it never delays input.
type Jobs<'a> = FuturesUnordered<Pin<Box<dyn Future<Output = Job> + 'a>>>;

/// Clipboard work that finished.
enum Job {
    /// A read of the clipboard for a peer.
    Read {
        read: u32,
        data: Result<Vec<u8>, String>,
    },
    /// A paste answered, or why it failed.
    Served(Result<()>),
}

/// The Linux formats mkc offers each wire format as, best first.
fn linux_types(wire: &str) -> &'static [&'static str] {
    match wire {
        format::TEXT => &[clipboard::TEXT, "text/plain"],
        format::HTML => &["text/html"],
        format::PNG => &["image/png"],
        FILES => &uris::TYPES,
        _ => &[],
    }
}

/// Copied files, on the wire.
const FILES: &str = mkc_proto::bundle::FORMAT;
/// The wire formats, as their names are kept.
const WIRE: [&str; 4] = [format::TEXT, format::HTML, format::PNG, FILES];

/// The wire format of a Linux format mkc offered.
fn wire_format(mime_type: &str) -> Option<&'static str> {
    WIRE.into_iter()
        .find(|wire| linux_types(wire).contains(&mime_type))
}

/// The wire formats another app's selection can be read in.
fn wire_formats(change: &OwnerChange) -> Vec<String> {
    WIRE.into_iter()
        .filter(|wire| source_type(wire, change).is_some())
        .map(String::from)
        .collect()
}

/// The Linux format to read `wire` from, in another app's selection.
fn source_type(wire: &str, change: &OwnerChange) -> Option<&'static str> {
    match wire {
        format::TEXT => change.text_format(),
        format::HTML => change.offers("text/html").then_some("text/html"),
        format::PNG => change.offers("image/png").then_some("image/png"),
        FILES => uris::TYPES
            .into_iter()
            .find(|mime_type| change.offers(mime_type)),
        _ => None,
    }
}

/// The next item of an optional stream; pending forever once the stream is absent or ended.
async fn next<S: Stream + Unpin>(slot: &mut Option<S>) -> S::Item {
    if let Some(stream) = slot {
        if let Some(item) = stream.next().await {
            return item;
        }
        *slot = None;
    }
    pending().await
}

/// The output of an optional future in flight, which then leaves its slot; pending forever while
/// the slot is empty.
async fn finish<F: Future + Unpin>(slot: &mut Option<F>) -> F::Output {
    if let Some(future) = slot {
        let output = future.await;
        *slot = None;
        return output;
    }
    pending().await
}

async fn next_received(slot: &mut Option<EiReceiver>) -> Result<Option<Received>> {
    match slot {
        Some(receiver) => receiver.next().await,
        None => pending().await,
    }
}

async fn run(
    options: Options,
    mut commands: UnboundedReceiver<Command>,
    events: UnboundedSender<Event>,
    mut ready: oneshot::Sender<Result<Vec<Monitor>>>,
) {
    let opened = tokio::select! {
        opened = open(&options) => opened,
        // The agent gave up on this start, as on a dialog GNOME lost: stop waiting for it.
        () = ready.closed() => return,
    };
    let (remote, sender, absolute, mut capture) = match opened {
        Ok(opened) => opened,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    // Without capture this machine can still be controlled: a refusal or failure here costs
    // only the sending half.
    let not_capturing = |err: anyhow::Error| {
        let _ = events.send(Event::Limitation(format!(
            "this machine cannot send its pointer to others: {err:#}"
        )));
    };
    let capture_result = match capture.take() {
        Some(Ok(session)) => match connect_capture(&session).await {
            Ok(receiver) => Some((session, receiver)),
            Err(err) => {
                not_capturing(err);
                None
            }
        },
        Some(Err(err)) => {
            not_capturing(err);
            None
        }
        None => None,
    };
    let (capture, mut receiver) = match capture_result {
        Some((session, receiver)) => (Some(session), Some(receiver)),
        None => (None, None),
    };
    let clipboard = match SessionClipboard::new(&remote).await {
        Ok(clipboard) => Some(clipboard),
        Err(err) => {
            let _ = events.send(Event::Limitation(format!(
                "the clipboard is not shared: {err:#}"
            )));
            None
        }
    };
    let mut activations: Option<Boxed<'_, Activation>> = None;
    let mut interruptions: Option<Boxed<'_, Interruption>> = None;
    if let Some(capture) = &capture {
        match (capture.activations().await, capture.interruptions().await) {
            (Ok(activated), Ok(interrupted)) => {
                activations = Some(Box::pin(activated));
                interruptions = Some(Box::pin(interrupted));
            }
            (Err(err), _) | (_, Err(err)) => {
                not_capturing(err.context("listening for captures"));
                receiver = None;
            }
        }
    }
    let mut owner_changes: Option<Boxed<'_, OwnerChange>> = None;
    let mut pastes: Option<Boxed<'_, (String, u32)>> = None;
    if let Some(clipboard) = &clipboard {
        match (
            clipboard.owner_changes().await,
            clipboard.paste_requests().await,
        ) {
            (Ok(changes), Ok(requests)) => {
                owner_changes = Some(Box::pin(changes));
                pastes = Some(Box::pin(requests));
            }
            (Err(err), _) | (_, Err(err)) => {
                let _ = events.send(Event::Limitation(format!(
                    "the clipboard is not shared: {err:#}"
                )));
            }
        }
    }

    let zones = capture.as_ref().and_then(|capture| {
        Desktop::new(
            capture
                .zones()
                .iter()
                .map(|zone| Rect::new(zone.x, zone.y, zone.width, zone.height)),
        )
    });
    let idle = IdleMonitor::connect().await.ok();
    // KDE has no GNOME idle monitor, but reports idleness through Wayland.
    let idle_watch = if idle.is_none() {
        IdleWatch::connect(None, LOCAL_QUIET_MS).ok()
    } else {
        None
    };
    let mut backend = Backend {
        desktop: Desktop::new(sender.regions()).or_else(|| zones.clone()),
        sender,
        absolute,
        held: Held::default(),
        events,
        cursor: (0.0, 0.0),
        zones,
        watched: Vec::new(),
        edges: options.edges.clone(),
        enabled: false,
        armed: false,
        active: None,
        offered: Vec::new(),
        pasting: HashMap::new(),
        token: 0,
        source: None,
        idle,
        idle_watch,
        receiving: false,
        local_reported: false,
        injected_at: Instant::now(),
        emulating: false,
        early: Vec::new(),
    };
    if !absolute {
        backend.limitation(
            "the desktop offers no absolute pointer, so mkc cannot tell when another machine's \
             pointer comes back to this edge; use the release keys there"
                .into(),
        );
    }
    if backend.idle.is_none() && backend.idle_watch.is_none() {
        backend.limitation(
            "this desktop reports no idleness, so touching this machine's own mouse does not \
             take control back from another machine; the release keys on that machine do"
                .into(),
        );
    }
    let _ = ready.send(Ok(backend.monitors()));

    let mut pump = tokio::time::interval(PUMP_INTERVAL);
    let mut idle_poll = tokio::time::interval(IDLE_POLL);
    // Arming and disarming the barriers takes a round trip through the portal to the
    // compositor; it runs beside the commands, so that it never delays placing the pointer.
    type Arming<'a> = Pin<Box<dyn Future<Output = (bool, Result<()>)> + 'a>>;
    let mut arming: Option<Arming<'_>> = None;
    let mut jobs: Jobs<'_> = FuturesUnordered::new();
    let mut shortcuts: Option<Shortcuts> = None;
    let mut hotkey_presses: Option<Boxed<'static, String>> = None;
    loop {
        if arming.is_none()
            && backend.armed != backend.enabled
            && let Some(capture) = capture.as_ref()
        {
            let arm = backend.armed;
            arming = Some(Box::pin(async move {
                let result = if arm {
                    capture.enable().await
                } else {
                    capture.disable().await
                };
                (arm, result)
            }));
        }
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                let mut next = None;
                let command = coalesce(command, &mut commands, &mut next);
                for command in std::iter::once(command).chain(next) {
                    // The desktop reports hotkeys through a portal session of their own.
                    if let Command::Hotkeys(specs) = command {
                        match bind_hotkeys(&mut shortcuts, &specs).await {
                            Ok(stream) => hotkey_presses = stream,
                            Err(err) => backend.limitation(format!(
                                "the hotkeys do not work on this desktop: {err:#}"
                            )),
                        }
                        continue;
                    }
                    let name = command.name();
                    let started = Instant::now();
                    if let Err(err) = backend.execute(command, capture.as_ref(), clipboard.as_ref(), &mut jobs).await {
                        backend.problem(format!("{err:#}"));
                    }
                    let took = started.elapsed();
                    if took > SLOW_COMMAND {
                        backend.problem(format!(
                            "slow desktop command: {name} took {} ms",
                            took.as_millis()
                        ));
                    }
                }
            }
            (arm, result) = finish(&mut arming) => match result {
                Ok(()) => backend.enabled = arm,
                Err(err) => {
                    let what = if arm { "arming" } else { "disarming" };
                    backend.problem(format!("{what} the edge barriers failed: {err:#}"));
                    // Try again only when the engine asks again.
                    backend.armed = backend.enabled;
                }
            },
            activation = next(&mut activations) => {
                backend.activated(activation, capture.as_ref()).await;
            }
            interruption = next(&mut interruptions) => {
                if interruption == Interruption::ZonesChanged {
                    backend.zones_changed(capture.as_ref()).await;
                } else {
                    backend.interrupted(interruption);
                }
            }
            received = next_received(&mut receiver) => match received {
                Ok(Some(Received::Input(event))) => backend.captured(event),
                Ok(Some(Received::Started)) => backend.emulating = true,
                Ok(Some(Received::Stopped)) => {
                    backend.emulating = false;
                    backend.early.clear();
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    backend.problem("the desktop closed the capture connection".into());
                    receiver = None;
                }
            },
            change = next(&mut owner_changes) => backend.clipboard_changed(change),
            id = next(&mut hotkey_presses) => {
                if let Some(index) = id.strip_prefix("hotkey-").and_then(|n| n.parse().ok()) {
                    let _ = backend.events.send(Event::Hotkey(index));
                }
            }
            (mime_type, serial) = next(&mut pastes) => {
                backend.paste(&mime_type, serial, clipboard.as_ref(), &mut jobs);
            }
            Some(job) = jobs.next(), if !jobs.is_empty() => backend.finished(job),
            _ = idle_poll.tick() => {
                backend.check_local_input().await;
                backend.check_regions();
            }
            _ = pump.tick() => {
                if let Err(err) = backend.sender.pump() {
                    backend.problem(format!("lost the injection connection: {err:#}"));
                    break;
                }
            }
        }
    }

    // The engine has gone: leave nothing pressed or captured.
    let _ = backend
        .execute(Command::ReleaseAll, None, None, &mut jobs)
        .await;
    // Answer the pastes still in hand, briefly, so no app is left waiting on the session.
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while jobs.next().await.is_some() {}
    })
    .await;
    drop(jobs);
    if let Some(capture) = &capture {
        if let Some(activation) = backend.active.take() {
            let _ = capture.release(&activation, activation.cursor).await;
        }
        let _ = capture.close().await;
    }
    drop(hotkey_presses);
    if let Some(shortcuts) = shortcuts {
        let _ = shortcuts.close().await;
    }
    drop(activations);
    drop(interruptions);
    drop(owner_changes);
    drop(pastes);
    drop(clipboard);
    let _ = remote.close().await;
}

/// The RemoteDesktop session with a ready libei sender, whether it offers an absolute pointer,
/// and, when this machine sends, the capture session or why there is none.
async fn open(
    options: &Options,
) -> Result<(
    RemoteDesktopSession,
    EiSender,
    bool,
    Option<Result<CaptureSession>>,
)> {
    let remote = RemoteDesktopSession::start()
        .await
        .context("starting a RemoteDesktop session")?;
    ensure!(
        remote.has_keyboard_and_pointer(),
        "the desktop granted no keyboard and pointer access"
    );
    let socket = remote.connect_to_eis().await?;
    let mut sender = EiSender::connect(socket, "mkc").await?;
    sender
        .wait_until_ready(
            &[
                DeviceCapability::Keyboard,
                DeviceCapability::Button,
                DeviceCapability::Scroll,
            ],
            Duration::from_secs(5),
        )
        .await
        .context("waiting for the desktop's input devices")?;
    let absolute = sender
        .wait_until_ready(&[DeviceCapability::PointerAbsolute], Duration::from_secs(2))
        .await
        .is_ok()
        && !sender.regions().is_empty();
    let capture = if options.receive_only || options.edges.is_empty() {
        None
    } else {
        Some(
            CaptureSession::start(&options.edges)
                .await
                .context("starting an InputCapture session"),
        )
    };
    Ok((remote, sender, absolute, capture))
}

/// Binds `specs` as the desktop's global shortcuts, starting their session the first time, and
/// returns the presses: each shortcut's ID is `hotkey-` and its position.
async fn bind_hotkeys(
    shortcuts: &mut Option<Shortcuts>,
    specs: &[HotkeySpec],
) -> Result<Option<Boxed<'static, String>>> {
    if specs.is_empty() {
        if let Some(session) = shortcuts.take() {
            let _ = session.close().await;
        }
        return Ok(None);
    }
    if shortcuts.is_none() {
        *shortcuts = Some(Shortcuts::start().await?);
    }
    let Some(session) = shortcuts.as_ref() else {
        return Ok(None);
    };
    let wanted: Vec<Wanted> = specs
        .iter()
        .enumerate()
        .map(|(index, spec)| Wanted {
            id: format!("hotkey-{index}"),
            description: spec.description.clone(),
            keys: spec.keys.clone(),
        })
        .collect();
    let presses = session.activations().await?;
    session.bind(&wanted).await?;
    Ok(Some(Box::pin(presses)))
}

async fn connect_capture(capture: &CaptureSession) -> Result<EiReceiver> {
    let socket = capture.connect_to_eis().await?;
    EiReceiver::connect(socket, "mkc").await
}

struct Backend {
    sender: EiSender,
    /// Whether the sender can place the pointer absolutely.
    absolute: bool,
    held: Held,
    events: UnboundedSender<Event>,
    /// The monitors injection moves the pointer across.
    desktop: Option<Desktop>,
    /// Where mkc has put the pointer while another machine controls this one.
    cursor: (f64, f64),
    /// The monitors as the capture session reports them.
    zones: Option<Desktop>,
    watched: Vec<Edge>,
    /// The edges peers sit beyond, along which the barriers run.
    edges: Vec<Edge>,
    /// Whether the capture barriers are armed.
    enabled: bool,
    /// Whether they should be.
    armed: bool,
    /// The capture in progress.
    active: Option<Activation>,
    /// The wire formats of the peer's copy mkc offers, while it owns the selection.
    offered: Vec<String>,
    /// Pastes of copied files, with the type each asked for.
    pasting: HashMap<u64, &'static str>,
    /// Counts other apps' changes of the selection, so a read names the one it is for.
    token: u64,
    /// Another app's selection, the latest.
    source: Option<OwnerChange>,
    /// GNOME's idle monitor, which reveals this machine's own input.
    idle: Option<IdleMonitor>,
    /// Elsewhere, as on KDE, the compositor's idleness reports.
    idle_watch: Option<IdleWatch>,
    /// Whether another machine controls this one.
    receiving: bool,
    /// Whether this machine's own input has been reported since the crossing began.
    local_reported: bool,
    /// When mkc last injected anything.
    injected_at: Instant,
    /// Whether the compositor is sending captured input.
    emulating: bool,
    /// Captured input that arrived before the portal announced the capture.
    early: Vec<InputEvent>,
}

impl Backend {
    fn problem(&self, problem: String) {
        let _ = self.events.send(Event::Problem(problem));
    }

    fn limitation(&self, limitation: String) {
        let _ = self.events.send(Event::Limitation(limitation));
    }

    fn monitors(&self) -> Vec<Monitor> {
        self.desktop
            .iter()
            .flat_map(Desktop::monitors)
            .map(|rect| Monitor {
                x: rect.x,
                y: rect.y,
                width: u32::try_from(rect.width).unwrap_or(0),
                height: u32::try_from(rect.height).unwrap_or(0),
                scale: 1.0,
            })
            .collect()
    }

    async fn execute<'c>(
        &mut self,
        command: Command,
        capture: Option<&CaptureSession>,
        clipboard: Option<&'c SessionClipboard<'_>>,
        jobs: &mut Jobs<'c>,
    ) -> Result<()> {
        match command {
            Command::Watch(edges) => {
                self.watched = edges;
                self.armed = capture.is_some() && !self.watched.is_empty();
            }
            Command::Edges(edges) => {
                let Some(capture) = capture else {
                    return Ok(());
                };
                // New barriers go onto disarmed ones; the run loop arms them again if wanted.
                if self.enabled {
                    capture.disable().await?;
                    self.enabled = false;
                }
                capture.set_edges(&edges).await?;
                self.edges = edges;
                self.zones = Desktop::new(
                    capture
                        .zones()
                        .iter()
                        .map(|zone| Rect::new(zone.x, zone.y, zone.width, zone.height)),
                );
            }
            // The run loop binds hotkeys through their own portal session.
            Command::Hotkeys(_) => {}
            // The compositor began capturing at the barrier already. Without that, as for a
            // switch asked for by the user, the portal has no way to start one.
            Command::Capture { .. } => {
                if self.active.is_none() {
                    self.problem(
                        "this desktop hands over its pointer only at an edge: move it past the \
                         edge to switch"
                            .into(),
                    );
                    let _ = self.events.send(Event::CaptureEnded);
                }
            }
            Command::Uncapture { edge, fraction } | Command::Decline { edge, fraction } => {
                self.release_capture(capture, Some(edge), Some(fraction))
                    .await?;
            }
            Command::Enter {
                edge,
                fraction,
                keys,
                buttons,
                locks,
            } => {
                if let Some(regions) = Desktop::new(self.sender.regions()) {
                    self.desktop = Some(regions);
                }
                if let Some(desktop) = &self.desktop {
                    let (x, y) = step_inside(desktop.point_on(edge, fraction), edge);
                    self.cursor = (f64::from(x), f64::from(y));
                    if self.absolute {
                        self.sender.send_absolute(self.cursor.0, self.cursor.1)?;
                    }
                }
                self.receiving = true;
                self.local_reported = false;
                self.injected_at = Instant::now();
                // Caps Lock and Num Lock follow the controlling machine's, so typing comes out
                // as it would there.
                if let (Some(wanted), Some(current)) = (locks, self.sender.locks()) {
                    for (wanted, current, key) in [
                        (wanted.caps, current.caps, HidUsage::CAPS_LOCK),
                        (wanted.num, current.num, HidUsage::NUM_LOCK),
                    ] {
                        if wanted != current {
                            self.inject(InputEvent::Key { key, pressed: true })?;
                            self.inject(InputEvent::Key {
                                key,
                                pressed: false,
                            })?;
                        }
                    }
                }
                for key in keys {
                    self.inject(InputEvent::Key { key, pressed: true })?;
                }
                for button in buttons {
                    self.inject(InputEvent::Button {
                        button,
                        pressed: true,
                    })?;
                }
            }
            Command::Inject(InputEvent::PointerMotion { dx, dy }) => self.motion(dx, dy)?,
            Command::Inject(event) => self.inject(event)?,
            Command::ReleaseAll => {
                for release in self.held.releases() {
                    self.sender.send(release)?;
                    self.injected_at = Instant::now();
                }
                self.sender.stop()?;
            }
            Command::Leave => self.receiving = false,
            Command::OfferClipboard(formats) => {
                if let Some(clipboard) = clipboard {
                    let types: Vec<&str> = formats
                        .iter()
                        .flat_map(|wire| linux_types(wire).iter().copied())
                        .collect();
                    clipboard
                        .offer_types(&types)
                        .await
                        .context("offering a peer's copy")?;
                    self.offered = formats;
                }
            }
            Command::ReadClipboard {
                read,
                token,
                format: wire,
                limit,
            } => {
                let source = self
                    .source
                    .as_ref()
                    .filter(|_| token == self.token)
                    .and_then(|change| source_type(&wire, change));
                match (clipboard, source) {
                    (Some(clipboard), Some(mime_type)) => jobs.push(Box::pin(async move {
                        let data = clipboard
                            .read(mime_type, limit)
                            .await
                            .map(|bytes| match wire.as_str() {
                                // Text arrives in whatever Unicode form the app chose.
                                format::TEXT | format::HTML => {
                                    mkc_core::clipboard::decode_text(&bytes).into_bytes()
                                }
                                FILES => uris::paths_text(&bytes),
                                _ => bytes,
                            })
                            .map_err(|err| format!("{err:#}"));
                        Job::Read { read, data }
                    })),
                    _ => {
                        let _ = self.events.send(Event::ClipboardRead {
                            read,
                            data: Err("the clipboard changed since that copy".into()),
                        });
                    }
                }
            }
            Command::Paste { paste, mut data } => {
                // Copied files come as their paths, which the type asked for lists its own way.
                if let (Some(mime_type), Some(paths)) = (self.pasting.remove(&paste), &data) {
                    data = Some(uris::from_paths_text(mime_type, paths));
                }
                if let (Some(clipboard), Ok(serial)) = (clipboard, u32::try_from(paste)) {
                    jobs.push(Box::pin(async move {
                        Job::Served(clipboard.serve_bytes(serial, data.as_deref()).await)
                    }));
                }
            }
        }
        Ok(())
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        if self.held.record(&event) {
            self.sender.send(event)?;
            self.injected_at = Instant::now();
        }
        Ok(())
    }

    fn motion(&mut self, dx: f64, dy: f64) -> Result<()> {
        let Some(desktop) = &self.desktop else {
            return self.sender.send(InputEvent::PointerMotion { dx, dy });
        };
        let (to, exit) = match desktop.travel(self.cursor, dx, dy) {
            Travel::Moved(to) => (to, None),
            Travel::Exited { edge, at } => (at, Some((edge, desktop.fraction_along(edge, at)))),
        };
        if self.absolute {
            self.sender.send_absolute(to.0, to.1)?;
        } else {
            self.sender.send(InputEvent::PointerMotion {
                dx: to.0 - self.cursor.0,
                dy: to.1 - self.cursor.1,
            })?;
        }
        self.cursor = to;
        self.injected_at = Instant::now();
        if let Some((edge, fraction)) = exit {
            let _ = self.events.send(Event::PointerExit { edge, fraction });
        }
        Ok(())
    }

    /// Ends the capture in progress, with the pointer just inside `edge` at `fraction`, or where
    /// the capture began.
    async fn release_capture(
        &mut self,
        capture: Option<&CaptureSession>,
        edge: Option<Edge>,
        fraction: Option<f32>,
    ) -> Result<()> {
        let (Some(capture), Some(activation)) = (capture, self.active.take()) else {
            return Ok(());
        };
        let cursor = match (edge, fraction, &self.zones) {
            (Some(edge), Some(fraction), Some(zones)) => {
                let (x, y) = zones.point_on(edge, fraction);
                Some(inside_from(edge, (f64::from(x), f64::from(y))))
            }
            (Some(edge), _, _) => activation.cursor.map(|at| inside_from(edge, at)),
            _ => activation.cursor,
        };
        capture
            .release(&activation, cursor)
            .await
            .context("ending the capture")
    }

    async fn activated(&mut self, activation: Activation, capture: Option<&CaptureSession>) {
        let edge = activation
            .edge
            .or_else(|| (self.watched.len() == 1).then(|| self.watched[0]));
        self.active = Some(activation);
        match (edge, activation.cursor, &self.zones) {
            (Some(edge), Some(cursor), Some(zones)) if self.watched.contains(&edge) => {
                let _ = self.events.send(Event::EdgeHit {
                    edge,
                    fraction: zones.fraction_along(edge, cursor),
                    locks: self.sender.locks(),
                });
                // libei delivers captured input before the portal announces the capture; send
                // what arrived meanwhile, after the crossing it belongs to.
                for event in self.early.drain(..) {
                    let _ = self.events.send(Event::Input(event));
                }
            }
            // A barrier that leads nowhere now: hand the input straight back.
            _ => {
                self.early.clear();
                if let Err(err) = self.release_capture(capture, edge, None).await {
                    self.problem(format!("{err:#}"));
                }
            }
        }
    }

    /// The monitors changed: the barriers go along the new edges, and the pointer is placed on
    /// the new monitors.
    async fn zones_changed(&mut self, capture: Option<&CaptureSession>) {
        let Some(capture) = capture else {
            return;
        };
        if self.enabled {
            if let Err(err) = capture.disable().await {
                self.problem(format!("disarming the edge barriers failed: {err:#}"));
            }
            self.enabled = false;
        }
        if let Err(err) = capture.set_edges(&self.edges).await {
            self.problem(format!(
                "setting the barriers on the new monitors failed: {err:#}"
            ));
            return;
        }
        self.zones = Desktop::new(
            capture
                .zones()
                .iter()
                .map(|zone| Rect::new(zone.x, zone.y, zone.width, zone.height)),
        );
        self.desktop = Desktop::new(self.sender.regions()).or_else(|| self.zones.clone());
        let _ = self.events.send(Event::Monitors(self.monitors()));
    }

    /// Follows the injection's monitors, which the desktop changes when monitors come and go.
    fn check_regions(&mut self) {
        let Some(regions) = Desktop::new(self.sender.regions()) else {
            return;
        };
        if self
            .desktop
            .as_ref()
            .is_some_and(|desktop| desktop.monitors() == regions.monitors())
        {
            return;
        }
        self.desktop = Some(regions);
        let _ = self.events.send(Event::Monitors(self.monitors()));
    }

    fn interrupted(&mut self, interruption: Interruption) {
        self.early.clear();
        if self.active.take().is_some() {
            let _ = self.events.send(Event::CaptureEnded);
        }
        // The run loop arms the barriers again if they are still wanted.
        if interruption == Interruption::Disabled {
            self.enabled = false;
        }
    }

    fn captured(&mut self, event: InputEvent) {
        if self.active.is_some() {
            let _ = self.events.send(Event::Input(event));
        } else if self.emulating && self.early.len() < EARLY_EVENTS {
            self.early.push(event);
        }
    }

    /// While another machine controls this one, reports input newer than mkc's own last
    /// injection: the user took this machine's own mouse or keyboard.
    async fn check_local_input(&mut self) {
        // Read even while nothing is watched, so an old report is not taken for a new one.
        let resumed = self
            .idle_watch
            .as_mut()
            .is_some_and(|watch| watch.resumed().unwrap_or(false));
        if !self.receiving || self.local_reported {
            return;
        }
        if self.idle_watch.is_some() {
            if resumed && self.injected_at.elapsed() >= LOCAL_GRACE {
                self.local_reported = true;
                let _ = self.events.send(Event::LocalInput);
            }
            return;
        }
        let Some(idle) = &self.idle else {
            return;
        };
        let since = self.injected_at.elapsed();
        if since < LOCAL_GRACE {
            return;
        }
        if let Ok(idle) = idle.idle_time().await
            && idle + LOCAL_MARGIN < since
        {
            self.local_reported = true;
            let _ = self.events.send(Event::LocalInput);
        }
    }

    fn clipboard_changed(&mut self, change: OwnerChange) {
        if change.ours {
            return;
        }
        // Another app owns the selection now.
        self.offered.clear();
        self.token += 1;
        let formats = if change.sensitive() {
            Vec::new()
        } else {
            wire_formats(&change)
        };
        self.source = Some(change);
        let _ = self.events.send(Event::ClipboardChanged {
            token: self.token,
            formats,
        });
    }

    /// An app pastes mkc's offer: ask the engine for the peer's data, or refuse a format mkc
    /// never offered.
    fn paste<'c>(
        &mut self,
        mime_type: &str,
        serial: u32,
        clipboard: Option<&'c SessionClipboard<'_>>,
        jobs: &mut Jobs<'c>,
    ) {
        match wire_format(mime_type)
            .filter(|wire| self.offered.iter().any(|offered| offered == wire))
        {
            Some(wire) => {
                if wire == FILES
                    && let Some(mime_type) =
                        uris::TYPES.into_iter().find(|known| *known == mime_type)
                {
                    self.pasting.insert(u64::from(serial), mime_type);
                }
                let _ = self.events.send(Event::PasteWanted {
                    paste: u64::from(serial),
                    format: wire.to_owned(),
                });
            }
            None => {
                if let Some(clipboard) = clipboard {
                    jobs.push(Box::pin(async move {
                        Job::Served(clipboard.serve_bytes(serial, None).await)
                    }));
                }
            }
        }
    }

    fn finished(&mut self, job: Job) {
        match job {
            Job::Read { read, data } => {
                let _ = self.events.send(Event::ClipboardRead { read, data });
            }
            Job::Served(Ok(())) => {}
            Job::Served(Err(err)) => self.problem(format!("a paste failed: {err:#}")),
        }
    }
}

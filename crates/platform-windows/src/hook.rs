//! Low-level keyboard and mouse hooks on a dedicated thread.
//!
//! The hook callbacks only classify each event, queue it and return, because Windows silently
//! removes a low-level hook whose callback overruns `LowLevelHooksTimeout`, at most one second. A
//! watchdog pings the thread and reinstalls the hooks after any stall approaching that.

use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use mkc_core::input::{InputEvent, PointerButton};
use mkc_core::layout::{Desktop, Edge, Rect, Travel};
use mkc_proto::HidUsage;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC_EX, MapVirtualKeyW};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, HC_ACTION, HHOOK, HWND_TOPMOST, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED,
    LLKHF_UP, LLMHF_INJECTED, LWA_ALPHA, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, RegisterClassExW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursor,
    SetCursorPos, SetLayeredWindowAttributes, SetWindowPos, SetWindowsHookExW, ShowWindow,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_USER, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, XBUTTON1,
};
use windows::core::w;

use crate::display;
use crate::inject::MKC_MARK;
use crate::keys::{self, HookKey};

/// What the hooks do with input.
#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    /// Let all input through, and report when the pointer pushes past one of `edges` of the
    /// desktop.
    Watch { edges: Vec<Edge> },
    /// The pointer is on another machine: swallow all input but mkc's own, keep the cursor parked
    /// and hidden at `park`, and report pointer motion as deltas from the parking point.
    Remote { park: (i32, i32) },
    /// Swallow all input but mkc's own and report it, with pointer motion as deltas from the
    /// cursor's position, for mkc to inject straight back: the local loop test.
    Mirror,
    /// Another machine controls this one: let all input through, and report the first input
    /// from this machine's own mouse, which takes control back.
    Controlled,
}

/// What the hooks report.
#[derive(Debug, Clone, PartialEq)]
pub enum HookEvent {
    /// Input, translated to mkc's model.
    Input(InputEvent),
    /// The pointer pushed past a watched desktop edge; Windows holds it at `at`, on the edge.
    Edge { edge: Edge, at: (i32, i32) },
    /// A key with no HID usage, by virtual-key code and scan code.
    UnmappedKey { vk: u32, scan: u32 },
    /// Windows' fake left Ctrl ahead of AltGr was dropped.
    FakeAltGrCtrl,
    /// The hook thread stalled for this long, so the hooks were reinstalled.
    Reinstalled(Duration),
    /// In `Controlled` mode, this machine's own mouse moved or clicked. Reported once per switch
    /// into the mode, and not in its first moments, which may still carry mkc's own cursor
    /// placement.
    LocalInput,
    /// Outside `Remote` mode, the hotkey at this position in [`Hooks::set_hotkeys`] was
    /// pressed. Its last key went no further.
    Hotkey(usize),
}

/// The hotkeys, each as keys held together, shared with the hook thread.
type Hotkeys = Arc<Mutex<Vec<Vec<HidUsage>>>>;

/// Asks the hook thread to switch modes; the mode waits in `Hooks::pending`.
const WM_SET_MODE: u32 = WM_APP + 1;
/// The watchdog's ping, carrying the tick count when it was sent.
const WM_PING: u32 = WM_APP + 2;
/// A stall this long reinstalls the hooks, well inside Windows' one-second limit.
const STALL_LIMIT: Duration = Duration::from_millis(500);
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(250);
/// The side of the window that hides the parked cursor.
const HIDER_SIZE: i32 = 64;
/// How long `Controlled` mode ignores local input after it begins.
const CONTROLLED_GRACE: Duration = Duration::from_millis(250);
/// While the pointer keeps pushing past a watched edge, the push is reported again this often,
/// so that a crossing refused for a moment still happens without backing off first.
const EDGE_REPEAT: Duration = Duration::from_millis(100);

type PendingMode = Arc<Mutex<Option<(Mode, SyncSender<()>)>>>;

/// Low-level hooks running on their own thread until dropped.
pub struct Hooks {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    watchdog: Option<JoinHandle<()>>,
    /// Dropping it wakes the watchdog to stop at once, rather than at its next ping.
    stop_watchdog: Option<Sender<()>>,
    pending: PendingMode,
    hotkeys: Hotkeys,
}

impl Hooks {
    /// Installs the hooks on a new thread, in `mode`, and returns them with the receiver of
    /// what they report.
    pub fn start(mode: Mode) -> Result<(Self, Receiver<HookEvent>)> {
        Self::start_on(mode, None)
    }

    /// Reports `hotkeys`, each as keys held together, as [`HookEvent::Hotkey`] outside `Remote`
    /// mode. Replaces the ones given before.
    pub fn set_hotkeys(&self, hotkeys: Vec<Vec<HidUsage>>) {
        *self
            .hotkeys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hotkeys;
    }

    /// Installs the hooks on a new thread attached to `desktop`, as
    /// [`crate::desktop::InputDesktop::raw`] gives it, or on this process's own desktop. Hooks see
    /// only the input of their thread's desktop. The desktop must stay open while they run.
    pub fn start_on(mode: Mode, desktop: Option<isize>) -> Result<(Self, Receiver<HookEvent>)> {
        let (events_tx, events) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let pending: PendingMode = Arc::default();
        let thread_pending = Arc::clone(&pending);
        let hotkeys: Hotkeys = Arc::default();
        let thread_hotkeys = Arc::clone(&hotkeys);
        let thread = std::thread::Builder::new()
            .name("mkc-hooks".into())
            .spawn(move || {
                run(
                    mode,
                    desktop,
                    events_tx,
                    thread_pending,
                    thread_hotkeys,
                    ready_tx,
                );
            })
            .context("starting the hook thread")?;
        let thread_id = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .context("the hook thread did not start")??;

        let (stop_watchdog, stop) = mpsc::channel::<()>();
        let watchdog = std::thread::Builder::new()
            .name("mkc-hook-watchdog".into())
            .spawn(move || {
                loop {
                    // SAFETY: the calls take no pointers; a ping to an exited thread just fails.
                    unsafe {
                        let sent = GetTickCount64();
                        let _ = PostThreadMessageW(
                            thread_id,
                            WM_PING,
                            WPARAM(0),
                            LPARAM(sent as isize),
                        );
                    }
                    if !matches!(
                        stop.recv_timeout(WATCHDOG_INTERVAL),
                        Err(RecvTimeoutError::Timeout)
                    ) {
                        return;
                    }
                }
            })
            .ok();
        let hooks = Self {
            thread_id,
            thread: Some(thread),
            watchdog,
            stop_watchdog: Some(stop_watchdog),
            pending,
            hotkeys,
        };
        Ok((hooks, events))
    }

    /// Switches modes and waits until the hook thread has.
    pub fn set_mode(&self, mode: Mode) -> Result<()> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Some((mode, ack_tx));
        // SAFETY: the call takes no pointers.
        unsafe { PostThreadMessageW(self.thread_id, WM_SET_MODE, WPARAM(0), LPARAM(0)) }
            .context("signalling the hook thread")?;
        ack_rx
            .recv_timeout(Duration::from_secs(2))
            .context("the hook thread did not switch modes")
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        drop(self.stop_watchdog.take());
        // SAFETY: the call takes no pointers.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
    }
}

/// The hook thread's state. Windows calls the hook procedures on the thread that installed the
/// hooks, so the state is thread-local and needs no lock.
struct State {
    mode: Mode,
    events: Sender<HookEvent>,
    keyboard: HHOOK,
    mouse: HHOOK,
    hider: Hider,
    /// The monitors, for telling where moves take the cursor.
    desktop: Option<Desktop>,
    /// Keys whose press mkc swallowed; only their releases are swallowed too.
    keys_down: Vec<HidUsage>,
    /// Modifiers held when the pointer left, whose presses Windows saw: their releases must
    /// reach Windows too, or they stay held here.
    held_before: Vec<HidUsage>,
    /// The scale of the monitor the pointer is parked on, while it is away: its motion goes
    /// out in 96-DPI pixels, so it moves as far by eye on the other machine.
    scale: f64,
    /// The hotkeys to report outside `Remote` mode.
    hotkeys: Hotkeys,
    /// Keys held down outside `Remote` mode, for the hotkeys.
    down: Vec<HidUsage>,
    /// Keys that completed a hotkey: their releases are swallowed too.
    hotkey_keys: Vec<HidUsage>,
    buttons_down: Vec<PointerButton>,
    /// The cursor's position, as of the last move mkc saw pass.
    cursor: (i32, i32),
    /// The watched edge the pointer is pushing past, and when that was last reported.
    pushing: Option<(Edge, Instant)>,
    /// When the current mode began.
    since: Instant,
    /// Whether `Controlled` mode has reported local input yet.
    local_reported: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn run(
    mode: Mode,
    desktop: Option<isize>,
    events: Sender<HookEvent>,
    pending: PendingMode,
    hotkeys: Hotkeys,
    ready: SyncSender<Result<u32>>,
) {
    // A thread moves to another desktop only before it owns windows or hooks.
    if let Some(desktop) = desktop {
        // SAFETY: the caller of `start_on` keeps the desktop open while the hooks run.
        if let Err(err) = unsafe { crate::desktop::attach_raw(desktop) } {
            let _ = ready.send(Err(err));
            return;
        }
    }
    // Windows holds all input until a low-level hook returns, so this thread must run at once.
    let _ = crate::priority::prioritize_thread(crate::priority::Urgency::Hooks);
    let mut message = MSG::default();
    // Other threads may post to this one only once it has a message queue.
    // SAFETY: `message` is a live MSG.
    let _ = unsafe { PeekMessageW(&mut message, None, WM_USER, WM_USER, PM_NOREMOVE) };
    let started = Hider::create().and_then(|hider| {
        let (keyboard, mouse) = install()?;
        Ok(State {
            mode: Mode::Watch { edges: Vec::new() },
            events,
            keyboard,
            mouse,
            hider,
            desktop: current_desktop(),
            keys_down: Vec::new(),
            held_before: Vec::new(),
            scale: 1.0,
            hotkeys,
            down: Vec::new(),
            hotkey_keys: Vec::new(),
            buttons_down: Vec::new(),
            cursor: cursor_position(),
            pushing: None,
            since: Instant::now(),
            local_reported: false,
        })
    });
    let mut state = match started {
        Ok(state) => state,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    state.apply(mode);
    STATE.with(|cell| *cell.borrow_mut() = Some(state));
    // SAFETY: the call takes no pointers.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));

    loop {
        // SAFETY: `message` is a live MSG; 0 means WM_QUIT and -1 an error.
        let got = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if got.0 == 0 || got.0 == -1 {
            break;
        }
        match message.message {
            WM_SET_MODE if message.hwnd.0.is_null() => {
                let request = pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if let Some((mode, ack)) = request {
                    with_state(|state| state.apply(mode));
                    let _ = ack.send(());
                }
            }
            WM_PING if message.hwnd.0.is_null() => {
                // SAFETY: the call takes no pointers.
                let now = unsafe { GetTickCount64() };
                let stall = Duration::from_millis(now.saturating_sub(message.lParam.0 as u64));
                if stall > STALL_LIMIT {
                    with_state(|state| state.reinstall(stall));
                }
            }
            _ => {
                // SAFETY: `message` came from GetMessageW.
                unsafe { DispatchMessageW(&message) };
            }
        }
    }
    STATE.with(|cell| {
        if let Some(state) = cell.borrow_mut().take() {
            state.shut_down();
        }
    });
}

fn with_state(apply: impl FnOnce(&mut State)) {
    STATE.with(|cell| {
        if let Ok(mut state) = cell.try_borrow_mut()
            && let Some(state) = state.as_mut()
        {
            apply(state);
        }
    });
}

fn install() -> Result<(HHOOK, HHOOK)> {
    // SAFETY: a null name asks for this executable's own module.
    let module: HINSTANCE = unsafe { GetModuleHandleW(None) }?.into();
    // SAFETY: the procedures match HOOKPROC and live as long as the program.
    let keyboard =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(module), 0) }
            .context("installing the keyboard hook")?;
    // SAFETY: as above.
    match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(module), 0) } {
        Ok(mouse) => Ok((keyboard, mouse)),
        Err(err) => {
            // SAFETY: the hook was installed above and is removed once.
            let _ = unsafe { UnhookWindowsHookEx(keyboard) };
            Err(anyhow!(err).context("installing the mouse hook"))
        }
    }
}

/// The monitors as a desktop, for following the cursor.
fn current_desktop() -> Option<Desktop> {
    Desktop::new(display::monitors().into_iter().map(Rect::from))
}

fn cursor_position() -> (i32, i32) {
    let mut at = POINT::default();
    // SAFETY: `at` is a live POINT.
    let _ = unsafe { GetCursorPos(&mut at) };
    (at.x, at.y)
}

impl State {
    fn apply(&mut self, mode: Mode) {
        let leaving_remote = matches!(self.mode, Mode::Remote { .. });
        self.keys_down.clear();
        self.held_before = if matches!(mode, Mode::Remote { .. }) {
            crate::state::modifiers_held()
        } else {
            Vec::new()
        };
        if let Mode::Remote { park } = mode {
            self.scale = display::scale_at(park).max(0.5);
        }
        self.buttons_down.clear();
        self.pushing = None;
        self.since = Instant::now();
        self.local_reported = false;
        self.mode = mode;
        match self.mode {
            Mode::Remote { park } => {
                // Park first, so the first swallowed move measures from the parking point, then
                // cover the cursor and move it once more so Windows asks the hider for a cursor.
                // SAFETY: the calls take no pointers.
                let _ = unsafe { SetCursorPos(park.0, park.1) };
                self.hider.show_at(park);
                // SAFETY: as above.
                let _ = unsafe { SetCursorPos(park.0, park.1) };
            }
            Mode::Watch { .. } | Mode::Mirror | Mode::Controlled => {
                if leaving_remote {
                    self.hider.hide();
                }
                self.desktop = current_desktop();
                self.cursor = cursor_position();
            }
        }
    }

    fn reinstall(&mut self, stall: Duration) {
        // Windows may already have removed the hooks, so failures here are expected.
        // SAFETY: each handle came from SetWindowsHookExW and is removed at most once.
        unsafe {
            let _ = UnhookWindowsHookEx(self.keyboard);
            let _ = UnhookWindowsHookEx(self.mouse);
        }
        if let Ok((keyboard, mouse)) = install() {
            self.keyboard = keyboard;
            self.mouse = mouse;
        }
        self.send(HookEvent::Reinstalled(stall));
    }

    fn shut_down(self) {
        // SAFETY: each handle came from SetWindowsHookExW and is removed once.
        unsafe {
            let _ = UnhookWindowsHookEx(self.keyboard);
            let _ = UnhookWindowsHookEx(self.mouse);
        }
        self.hider.hide();
    }

    fn send(&self, event: HookEvent) {
        // The receiver is gone only while mkc shuts down.
        let _ = self.events.send(event);
    }

    /// Handles a keyboard event; true swallows it.
    fn on_key(&mut self, info: &KBDLLHOOKSTRUCT) -> bool {
        let injected = info.flags.0 & LLKHF_INJECTED.0 != 0;
        if injected && info.dwExtraInfo == MKC_MARK {
            return false;
        }
        if matches!(self.mode, Mode::Watch { .. } | Mode::Controlled) {
            return self.watch_hotkeys(info);
        }
        let pressed = info.flags.0 & LLKHF_UP.0 == 0;
        let extended = info.flags.0 & LLKHF_EXTENDED.0 != 0;
        match keys::classify(info.vkCode, info.scanCode, extended, scan_from_vk) {
            HookKey::FakeAltGrCtrl => {
                // Windows fakes the Ctrl again for each right Alt that mkc injects; that copy
                // must reach the application, or AltGr turns into plain right Alt.
                if injected {
                    return false;
                }
                if pressed {
                    self.send(HookEvent::FakeAltGrCtrl);
                }
                true
            }
            HookKey::Key(key) => {
                let held = self.keys_down.contains(&key);
                if self.held_before.contains(&key) {
                    // Held since before the pointer left: the other machine gets it too, at its
                    // first repeat, but its release must also reach Windows.
                    if pressed {
                        if !held {
                            self.keys_down.push(key);
                            self.send(HookEvent::Input(InputEvent::Key { key, pressed }));
                        }
                        return true;
                    }
                    self.held_before.retain(|down| *down != key);
                    if held {
                        self.keys_down.retain(|down| *down != key);
                        self.send(HookEvent::Input(InputEvent::Key { key, pressed }));
                    }
                    return false;
                }
                if pressed && held {
                    // The keyboard's own repeat: receivers repeat for themselves.
                    return true;
                }
                if !pressed && !held {
                    // Pressed before mkc took over; let Windows see the release.
                    return false;
                }
                if pressed {
                    self.keys_down.push(key);
                } else {
                    self.keys_down.retain(|down| *down != key);
                }
                self.send(HookEvent::Input(InputEvent::Key { key, pressed }));
                // Lock keys toggle here too, so this machine's lights and state stay those of
                // the other machine, which the next crossing would otherwise undo.
                !matches!(
                    key,
                    HidUsage::CAPS_LOCK | HidUsage::NUM_LOCK | HidUsage::SCROLL_LOCK
                )
            }
            HookKey::Unmapped => {
                if pressed {
                    self.send(HookEvent::UnmappedKey {
                        vk: info.vkCode,
                        scan: info.scanCode,
                    });
                }
                // In the loop test, a key mkc cannot send back must still work locally.
                !matches!(self.mode, Mode::Mirror)
            }
        }
    }

    /// Outside `Remote` mode: reports a hotkey when its keys are all down, and swallows the key
    /// that completed it, with its release. True swallows the key.
    fn watch_hotkeys(&mut self, info: &KBDLLHOOKSTRUCT) -> bool {
        let pressed = info.flags.0 & LLKHF_UP.0 == 0;
        let extended = info.flags.0 & LLKHF_EXTENDED.0 != 0;
        let HookKey::Key(key) = keys::classify(info.vkCode, info.scanCode, extended, scan_from_vk)
        else {
            return false;
        };
        if !pressed {
            self.down.retain(|down| *down != key);
            if self.hotkey_keys.contains(&key) {
                self.hotkey_keys.retain(|done| *done != key);
                return true;
            }
            return false;
        }
        if !self.down.contains(&key) {
            self.down.push(key);
        }
        let hotkey = self
            .hotkeys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .position(|keys| keys.contains(&key) && keys.iter().all(|key| self.down.contains(key)));
        match hotkey {
            Some(index) => {
                if !self.hotkey_keys.contains(&key) {
                    self.hotkey_keys.push(key);
                    self.send(HookEvent::Hotkey(index));
                }
                true
            }
            // The key's own repeat, while its hotkey is held: swallowed too.
            None => self.hotkey_keys.contains(&key),
        }
    }

    /// Follows a move in `Watch` mode, and reports a push past a watched outer edge.
    ///
    /// A low-level hook sees where a move would take the cursor before Windows clips it to the
    /// screen, so a push past an outer edge lands outside every monitor while Windows holds the
    /// cursor on the edge. Such a move is the push that crosses, not a later one that happens to
    /// land exactly on the edge pixel.
    fn follow(&mut self, to: (i32, i32), watched: [bool; 4]) {
        // Inside the hook, the cursor has not moved yet: Windows reports where it is now, which
        // also covers moves made with SetCursorPos, which no hook sees.
        let from = cursor_position();
        let Some(desktop) = &self.desktop else {
            self.cursor = to;
            return;
        };
        let start = (f64::from(from.0), f64::from(from.1));
        let travel = desktop.travel(start, f64::from(to.0) - start.0, f64::from(to.1) - start.1);
        let (landed, pushed) = match travel {
            Travel::Moved(landed) => (landed, None),
            Travel::Exited { edge, at } => (at, Some(edge)),
        };
        self.cursor = (landed.0 as i32, landed.1 as i32);
        let Some(edge) = pushed.filter(|&edge| {
            Edge::ALL
                .iter()
                .position(|&watched_edge| watched_edge == edge)
                .is_some_and(|index| watched[index])
        }) else {
            self.pushing = None;
            return;
        };
        let now = Instant::now();
        let due = self.pushing.is_none_or(|(last, reported)| {
            last != edge || now.duration_since(reported) >= EDGE_REPEAT
        });
        if due {
            self.pushing = Some((edge, now));
            self.send(HookEvent::Edge {
                edge,
                at: self.cursor,
            });
        }
    }

    /// Handles a mouse event; true swallows it.
    fn on_mouse(&mut self, message: u32, info: &MSLLHOOKSTRUCT) -> bool {
        let at = (info.pt.x, info.pt.y);
        let injected = info.flags & LLMHF_INJECTED != 0;
        if injected && info.dwExtraInfo == MKC_MARK {
            if message == WM_MOUSEMOVE {
                self.cursor = at;
            }
            return false;
        }
        let origin = match &self.mode {
            Mode::Controlled => {
                if message == WM_MOUSEMOVE {
                    self.cursor = at;
                }
                // Input another program injected is not the user's hand on this machine.
                if !injected && !self.local_reported && self.since.elapsed() >= CONTROLLED_GRACE {
                    self.local_reported = true;
                    self.send(HookEvent::LocalInput);
                }
                return false;
            }
            Mode::Watch { edges } => {
                if message == WM_MOUSEMOVE {
                    let watched = Edge::ALL.map(|edge| edges.contains(&edge));
                    self.follow(at, watched);
                }
                return false;
            }
            Mode::Remote { park } => *park,
            Mode::Mirror => self.cursor,
        };
        let wheel = (info.mouseData >> 16) as u16 as i16;
        let event = match message {
            WM_MOUSEMOVE => {
                let (dx, dy) = (at.0 - origin.0, at.1 - origin.1);
                if (dx, dy) == (0, 0) {
                    return true;
                }
                InputEvent::PointerMotion {
                    dx: f64::from(dx) / self.scale,
                    dy: f64::from(dy) / self.scale,
                }
            }
            WM_LBUTTONDOWN => return self.button(PointerButton::Left, true),
            WM_LBUTTONUP => return self.button(PointerButton::Left, false),
            WM_RBUTTONDOWN => return self.button(PointerButton::Right, true),
            WM_RBUTTONUP => return self.button(PointerButton::Right, false),
            WM_MBUTTONDOWN => return self.button(PointerButton::Middle, true),
            WM_MBUTTONUP => return self.button(PointerButton::Middle, false),
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let button = if wheel as u16 == XBUTTON1 {
                    PointerButton::Back
                } else {
                    PointerButton::Forward
                };
                return self.button(button, message == WM_XBUTTONDOWN);
            }
            // Windows counts a positive wheel delta as scrolling up, the opposite of mkc's model.
            WM_MOUSEWHEEL => InputEvent::ScrollDiscrete {
                x120: 0,
                y120: -i32::from(wheel),
            },
            WM_MOUSEHWHEEL => InputEvent::ScrollDiscrete {
                x120: i32::from(wheel),
                y120: 0,
            },
            _ => return false,
        };
        self.send(HookEvent::Input(event));
        true
    }

    fn button(&mut self, button: PointerButton, pressed: bool) -> bool {
        let held = self.buttons_down.contains(&button);
        if !pressed && !held {
            // Pressed before mkc took over; let Windows see the release.
            return false;
        }
        if pressed && !held {
            self.buttons_down.push(button);
        } else if !pressed {
            self.buttons_down.retain(|down| *down != button);
        }
        self.send(HookEvent::Input(InputEvent::Button { button, pressed }));
        true
    }
}

fn scan_from_vk(vk: u32) -> u32 {
    // SAFETY: the call takes no pointers.
    unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to the event's KBDLLHOOKSTRUCT for this call.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let mut swallow = false;
        with_state(|state| swallow = state.on_key(info));
        if swallow {
            return LRESULT(1);
        }
    }
    // SAFETY: passes the event on unchanged, as every hook must when it keeps it.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to the event's MSLLHOOKSTRUCT for this call.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let mut swallow = false;
        with_state(|state| swallow = state.on_mouse(wparam.0 as u32, info));
        if swallow {
            return LRESULT(1);
        }
    }
    // SAFETY: as in keyboard_proc.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// A tiny, nearly transparent topmost window that hides the parked cursor. Windows shows the
/// cursor the window under it asks for, and this one asks for none.
struct Hider {
    hwnd: HWND,
}

impl Hider {
    fn create() -> Result<Self> {
        // SAFETY: a null name asks for this executable's own module.
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }?.into();
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(hider_proc),
            hInstance: instance,
            lpszClassName: w!("mkc-cursor-hider"),
            ..Default::default()
        };
        // SAFETY: `class` is fully initialized. Registering twice in one process fails
        // harmlessly, and the window creation below reports any real problem.
        let _ = unsafe { RegisterClassExW(&class) };
        // SAFETY: the class was registered above; the strings are static.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("mkc-cursor-hider"),
                w!("mkc"),
                WS_POPUP,
                0,
                0,
                HIDER_SIZE,
                HIDER_SIZE,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .context("creating the cursor-hiding window")?;
        // Alpha 1 keeps it invisible yet still under the cursor for hit testing.
        // SAFETY: `hwnd` is the window created above.
        unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA) }?;
        Ok(Self { hwnd })
    }

    fn show_at(&self, (x, y): (i32, i32)) {
        // SAFETY: `hwnd` is this thread's live window.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x - HIDER_SIZE / 2,
                y - HIDER_SIZE / 2,
                HIDER_SIZE,
                HIDER_SIZE,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
    }

    fn hide(&self) {
        // SAFETY: `hwnd` is this thread's live window.
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
    }
}

impl Drop for Hider {
    fn drop(&mut self) {
        // SAFETY: the window belongs to this thread and is destroyed once.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

unsafe extern "system" fn hider_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_SETCURSOR {
        // SAFETY: a null cursor hides it while it is over this window.
        unsafe { SetCursor(None) };
        return LRESULT(1);
    }
    // SAFETY: default handling for every other message.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

//! The tray icon on Windows: an icon in the notification area whose colour and tooltip show
//! mkc's state, with a menu to quit.
//!
//! A thread of its own owns a hidden window, which receives the icon's clicks and Explorer's
//! announcement that the taskbar was recreated, when the icon must be added again.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use mkc_core::tray::{Pick, Tone, icon_rgba};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONDATAW_0,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, GetSystemMetrics, HICON, ICONINFO, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, MSG, MSGFLT_ALLOW, PostMessageW, PostThreadMessageW, RegisterClassExW,
    RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_CONTEXTMENU, WM_NULL, WM_QUIT, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, w};

/// The icon's clicks arrive as this message.
const WM_TRAY: u32 = WM_APP + 20;
/// Asks the tray thread to show the latest state.
const WM_REFRESH: u32 = WM_APP + 21;
/// The menu's Quit command.
const ID_QUIT: usize = 1;
/// The menu's Settings command.
const ID_SETTINGS: usize = 2;
/// The menu's command that keeps the pointer on this screen, or lets it go.
const ID_LOCK: usize = 3;
/// The icon's ID within mkc's window.
const ICON_ID: u32 = 1;
/// The icon chosen with the keyboard, as the Windows headers define it.
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

/// What the icon shows.
struct Shown {
    tone: Tone,
    text: String,
    /// Whether the pointer is kept on this screen, which the menu ticks.
    locked: bool,
}

type OnPick = Box<dyn Fn(Pick) + Send>;

/// How the icon behaves.
#[derive(Debug, Clone, Copy)]
pub struct TrayOptions {
    /// The menu offers Quit. mkc run by its service has none: the service would start it again.
    pub quit: bool,
    /// Without a taskbar yet, as at the sign-in screen, wait for Explorer to make one rather than
    /// fail.
    pub wait_for_taskbar: bool,
}

/// The icon in the notification area, until dropped.
pub struct Tray {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    shown: Arc<Mutex<Shown>>,
}

impl Tray {
    /// Shows the icon. Picking an item in its menu calls `on_pick`, on the tray's own thread.
    pub fn start(tone: Tone, text: &str, on_pick: OnPick, options: TrayOptions) -> Result<Self> {
        let shown = Arc::new(Mutex::new(Shown {
            tone,
            text: text.to_owned(),
            locked: false,
        }));
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread_shown = Arc::clone(&shown);
        let thread = std::thread::Builder::new()
            .name("mkc-tray".into())
            .spawn(move || run(thread_shown, on_pick, options, &ready_tx))
            .context("starting the tray thread")?;
        let thread_id = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .context("the tray thread did not start")??;
        Ok(Self {
            thread_id,
            thread: Some(thread),
            shown,
        })
    }

    /// Ticks, or unticks, the menu's item that keeps the pointer on this screen.
    pub fn set_locked(&self, locked: bool) {
        self.shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .locked = locked;
    }

    /// Changes the icon's colour and tooltip.
    pub fn show(&self, tone: Tone, text: &str) {
        {
            let mut shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
            shown.tone = tone;
            shown.text = text.to_owned();
        }
        // SAFETY: the call takes no pointers; a message to an exited thread just fails.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_REFRESH, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: as above.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The tray thread's state; the window procedure runs on this thread.
///
/// The menu runs a message loop of its own, which calls the window procedure again while the
/// first call is still under way: the state is never borrowed across a call that can do that.
struct State {
    window: HWND,
    shown: Arc<Mutex<Shown>>,
    on_pick: OnPick,
    options: TrayOptions,
    icon: Option<HICON>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    /// The message Explorer broadcasts when it recreates the taskbar.
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

fn run(
    shown: Arc<Mutex<Shown>>,
    on_pick: OnPick,
    options: TrayOptions,
    ready: &SyncSender<Result<u32>>,
) {
    let window = match create_window() {
        Ok(window) => window,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    // SAFETY: the string is a valid NUL-terminated literal.
    TASKBAR_CREATED.set(unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) });
    // When mkc runs as the system account, Explorer runs with less privilege, and Windows drops
    // its messages to mkc's window unless they are let through.
    for message in [WM_TRAY, TASKBAR_CREATED.get()] {
        // SAFETY: the window belongs to this thread; no filter details are asked for.
        let _ = unsafe { ChangeWindowMessageFilterEx(window, message, MSGFLT_ALLOW, None) };
    }
    STATE.with_borrow_mut(|state| {
        *state = Some(State {
            window,
            shown,
            on_pick,
            options,
            icon: None,
        });
    });
    let added = with_state(|state| state.add());
    // Explorer announces a new taskbar with TaskbarCreated, which adds the icon then.
    if let Some(Err(err)) = added
        && !options.wait_for_taskbar
    {
        let _ = ready.send(Err(err));
        // SAFETY: the window was created on this thread and is destroyed once.
        let _ = unsafe { DestroyWindow(window) };
        return;
    }
    // SAFETY: the call takes no pointers.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));

    let mut message = MSG::default();
    // SAFETY: `message` is a live MSG; a null window takes thread messages too.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
        if message.hwnd.is_invalid() && message.message == WM_REFRESH {
            with_state(State::refresh);
            continue;
        }
        // SAFETY: `message` came from GetMessageW.
        unsafe { DispatchMessageW(&message) };
    }
    if let Some(state) = STATE.with_borrow_mut(Option::take) {
        state.remove();
        // SAFETY: the window was created on this thread and is destroyed once.
        let _ = unsafe { DestroyWindow(state.window) };
    }
}

/// Runs `f` on the thread's state, unless it is gone or already in use further up the stack.
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|cell| {
        let mut state = cell.try_borrow_mut().ok()?;
        state.as_mut().map(f)
    })
}

fn create_window() -> Result<HWND> {
    // SAFETY: a null module name returns this executable's handle.
    let instance = unsafe { GetModuleHandleW(None) }.context("finding this module")?;
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: w!("mkc-tray"),
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised; registering twice fails harmlessly, and the window
    // creation below reports any real problem.
    let _ = unsafe { RegisterClassExW(&class) };
    // SAFETY: the class is registered; the window is never shown, and is destroyed by this
    // thread.
    unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("mkc-tray"),
            w!("mkc"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .context("creating the tray window")
}

impl State {
    fn data(&self) -> NOTIFYICONDATAW {
        let shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        let mut tip = [0u16; 128];
        for (slot, unit) in tip
            .iter_mut()
            .zip(format!("mkc: {}", shown.text).encode_utf16().take(127))
        {
            *slot = unit;
        }
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: ICON_ID,
            uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE | NIF_SHOWTIP,
            uCallbackMessage: WM_TRAY,
            hIcon: self.icon.unwrap_or_default(),
            szTip: tip,
            Anonymous: NOTIFYICONDATAW_0 {
                uVersion: NOTIFYICON_VERSION_4,
            },
            ..Default::default()
        }
    }

    fn replace_icon(&mut self) -> Result<()> {
        let tone = self
            .shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tone;
        let icon = create_icon(tone)?;
        if let Some(old) = self.icon.replace(icon) {
            // SAFETY: the old icon came from CreateIconIndirect and is no longer shown.
            let _ = unsafe { DestroyIcon(old) };
        }
        Ok(())
    }

    fn add(&mut self) -> Result<()> {
        self.replace_icon()?;
        let data = self.data();
        // SAFETY: `data` is a fully initialised NOTIFYICONDATAW.
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
        if !added.as_bool() {
            return Err(anyhow!("Windows did not add the tray icon"));
        }
        // SAFETY: as above.
        let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) };
        Ok(())
    }

    fn refresh(&mut self) {
        if self.replace_icon().is_ok() {
            let data = self.data();
            // SAFETY: `data` is a fully initialised NOTIFYICONDATAW.
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
        }
    }

    fn remove(&self) {
        let data = self.data();
        // SAFETY: `data` names the icon this window added.
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        if let Some(icon) = self.icon {
            // SAFETY: the icon came from CreateIconIndirect and is no longer shown.
            let _ = unsafe { DestroyIcon(icon) };
        }
    }

    fn text(&self) -> (String, bool) {
        let shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        (shown.text.clone(), shown.locked)
    }
}

/// Where an event on the icon happened, in screen pixels: two signed words, or nothing.
fn anchor(wparam: WPARAM) -> Option<POINT> {
    (wparam.0 != 0).then(|| POINT {
        x: i32::from(wparam.0 as u16 as i16),
        y: i32::from((wparam.0 >> 16) as u16 as i16),
    })
}

/// Shows the menu at `at`, or else at the cursor, and returns what was picked, if anything. Its
/// message loop calls the window procedure again, so this runs with the state released.
fn show_menu(
    window: HWND,
    at: Option<POINT>,
    text: &str,
    quit: bool,
    locked: bool,
) -> Option<Pick> {
    // A menu takes `&` to underline the next letter: a machine's name may hold one.
    let label: Vec<u16> = text.replace('&', "&&").encode_utf16().chain([0]).collect();
    // SAFETY: the menu is created, shown and destroyed here; the strings outlive the calls.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return None;
        };
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(label.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, ID_SETTINGS, w!("Settings…"));
        let tick = if locked { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(
            menu,
            MF_STRING | tick,
            ID_LOCK,
            w!("Keep the pointer on this screen"),
        );
        if quit {
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                ID_QUIT,
                w!("Quit mkc until the next sign-in"),
            );
        }
        let at = at.unwrap_or_else(|| {
            let mut cursor = POINT::default();
            let _ = GetCursorPos(&mut cursor);
            cursor
        });
        // The menu closes when the user clicks elsewhere only if mkc's window is in front.
        let _ = SetForegroundWindow(window);
        let picked = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            at.x,
            at.y,
            None,
            window,
            None,
        );
        let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match picked.0 as usize {
            ID_SETTINGS => Some(Pick::Settings),
            ID_LOCK => Some(Pick::ToggleLock),
            ID_QUIT => Some(Pick::Quit),
            _ => None,
        }
    }
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // A panic must not unwind into Windows, which would end the whole process.
    catch_unwind(AssertUnwindSafe(|| handle(window, message, wparam, lparam))).unwrap_or(LRESULT(0))
}

fn handle(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_TRAY {
        // With NOTIFYICON_VERSION_4, the low word carries the event, and `wparam` where on the
        // screen it happened.
        let event = (lparam.0 & 0xFFFF) as u32;
        // A click, or Enter on the icon, opens the settings window; the menu is on the other
        // button, or the menu key.
        if [NIN_SELECT, NIN_KEYSELECT].contains(&event) {
            with_state(|state| (state.on_pick)(Pick::Settings));
            return LRESULT(0);
        }
        if event == WM_CONTEXTMENU
            && let Some(((text, locked), quit)) =
                with_state(|state| (state.text(), state.options.quit))
        {
            let picked = show_menu(window, anchor(wparam), &text, quit, locked);
            // The menu's own message loop drops what was posted to this thread meanwhile.
            with_state(State::refresh);
            if let Some(pick) = picked {
                with_state(|state| (state.on_pick)(pick));
            }
        }
        return LRESULT(0);
    }
    if message != 0 && message == TASKBAR_CREATED.get() {
        let _ = with_state(State::add);
        return LRESULT(0);
    }
    // SAFETY: unhandled messages go to the default procedure unchanged.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// The tray icon at the system's small-icon size.
fn create_icon(tone: Tone) -> Result<HICON> {
    // SAFETY: the call takes no pointers.
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
    let rgba = icon_rgba(tone, size as u32);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            // Negative: rows run from the top.
            biHeight: -size,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    // SAFETY: `info` describes a 32-bit top-down bitmap; Windows allocates `bits` to match.
    let color = unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) }
        .context("creating the icon's bitmap")?;
    let bgra: Vec<u8> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[red, green, blue, alpha]| [blue, green, red, alpha])
        .collect();
    // SAFETY: the section holds size * size 32-bit pixels, as many bytes as `bgra`.
    unsafe { std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len()) };
    // The mask is all zeros: the colour bitmap's alpha decides what shows.
    let mask_bits = vec![0u8; (size as usize).div_ceil(16) * 2 * size as usize];
    // SAFETY: `mask_bits` holds a word-aligned 1-bit row for each of `size` rows.
    let mask = unsafe { CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr().cast())) };
    let icon_info = ICONINFO {
        fIcon: BOOL(1),
        hbmMask: mask,
        hbmColor: color,
        ..Default::default()
    };
    // SAFETY: both bitmaps are valid; Windows copies them into the icon.
    let icon = unsafe { CreateIconIndirect(&icon_info) };
    // SAFETY: the bitmaps were created above and are deleted once.
    unsafe {
        let _ = DeleteObject(HGDIOBJ(color.0));
        let _ = DeleteObject(HGDIOBJ(mask.0));
    }
    icon.context("creating the tray icon")
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};

    use mkc_core::tray::Tone;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, EndMenu, KillTimer, SetTimer, WM_CONTEXTMENU,
    };

    use super::{STATE, Shown, State, WM_TRAY, anchor, create_window, handle, with_state};

    thread_local! {
        /// Whether the state was free while the menu was open; unset if no menu opened.
        static FREE_IN_MENU: Cell<Option<bool>> = const { Cell::new(None) };
    }

    /// Runs within the menu's message loop: notes whether the state is free, and closes the menu.
    unsafe extern "system" fn close_menu(_: HWND, _: u32, _: usize, _: u32) {
        FREE_IN_MENU.set(Some(with_state(|_| ()).is_some()));
        // SAFETY: the call takes no pointers; it ends this thread's menu.
        let _ = unsafe { EndMenu() };
    }

    /// The menu's own message loop calls the window procedure again. While the state stayed
    /// borrowed across the menu, that second call panicked, and every click on the icon ended mkc.
    #[test]
    fn the_state_is_free_while_the_menu_is_open() {
        let free = std::thread::spawn(|| {
            let window = create_window().expect("creating the tray window");
            STATE.with_borrow_mut(|state| {
                *state = Some(State {
                    window,
                    shown: Arc::new(Mutex::new(Shown {
                        tone: Tone::Alone,
                        text: "Testing the menu".into(),
                        locked: false,
                    })),
                    on_pick: Box::new(|_| panic!("the test picks nothing")),
                    options: super::TrayOptions {
                        quit: true,
                        wait_for_taskbar: false,
                    },
                    icon: None,
                });
            });
            // SAFETY: the window belongs to this thread, whose message loops run the timer.
            unsafe { SetTimer(Some(window), 1, 100, Some(close_menu)) };
            handle(window, WM_TRAY, WPARAM(0), LPARAM(WM_CONTEXTMENU as isize));
            // SAFETY: the timer belongs to this thread's window.
            let _ = unsafe { KillTimer(Some(window), 1) };
            if let Some(state) = STATE.with_borrow_mut(Option::take) {
                state.remove();
            }
            // SAFETY: the window was created on this thread and is destroyed once.
            let _ = unsafe { DestroyWindow(window) };
            FREE_IN_MENU.get()
        })
        .join()
        .expect("the tray thread panicked");
        match free {
            Some(free) => assert!(free, "the state was held while the menu was open"),
            // CI's Windows runners have a desktop: there, the test must not pass without a menu.
            None if std::env::var_os("CI").is_some() => panic!("no menu opened"),
            None => eprintln!("no menu opened on this desktop: nothing to check"),
        }
    }

    #[test]
    fn events_carry_signed_screen_coordinates() {
        assert!(anchor(WPARAM(0)).is_none());
        let at = anchor(WPARAM(0x0438_FFF6)).expect("a position");
        assert_eq!((at.x, at.y), (-10, 1080));
    }
}

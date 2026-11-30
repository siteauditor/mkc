//! The tray icon on Windows: an icon in the notification area whose colour and tooltip show
//! mkc's state, with a menu to quit.
//!
//! A thread of its own owns a hidden window, which receives the icon's clicks and Explorer's
//! announcement that the taskbar was recreated, when the icon must be added again.

use std::cell::RefCell;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use mkc_core::tray::{Tone, icon_rgba};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONDATAW_0, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics,
    HICON, ICONINFO, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostThreadMessageW,
    RegisterClassExW, RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow, TPM_BOTTOMALIGN,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_CONTEXTMENU, WM_NULL, WM_QUIT,
    WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, w};

/// The icon's clicks arrive as this message.
const WM_TRAY: u32 = WM_APP + 20;
/// Asks the tray thread to show the latest state.
const WM_REFRESH: u32 = WM_APP + 21;
/// The menu's Quit command.
const ID_QUIT: usize = 1;
/// The icon's ID within mkc's window.
const ICON_ID: u32 = 1;

/// What the icon shows.
struct Shown {
    tone: Tone,
    text: String,
}

type OnQuit = Box<dyn Fn() + Send>;

/// The icon in the notification area, until dropped.
pub struct Tray {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    shown: Arc<Mutex<Shown>>,
}

impl Tray {
    /// Shows the icon. Picking Quit in its menu calls `on_quit`, on the tray's own thread.
    pub fn start(tone: Tone, text: &str, on_quit: OnQuit) -> Result<Self> {
        let shown = Arc::new(Mutex::new(Shown {
            tone,
            text: text.to_owned(),
        }));
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread_shown = Arc::clone(&shown);
        let thread = std::thread::Builder::new()
            .name("mkc-tray".into())
            .spawn(move || run(thread_shown, on_quit, &ready_tx))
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
struct State {
    window: HWND,
    shown: Arc<Mutex<Shown>>,
    on_quit: OnQuit,
    icon: Option<HICON>,
    /// Explorer broadcasts this when it recreates the taskbar.
    taskbar_created: u32,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn run(shown: Arc<Mutex<Shown>>, on_quit: OnQuit, ready: &SyncSender<Result<u32>>) {
    let window = match create_window() {
        Ok(window) => window,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    // SAFETY: the string is a valid NUL-terminated literal.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    STATE.with_borrow_mut(|state| {
        *state = Some(State {
            window,
            shown,
            on_quit,
            icon: None,
            taskbar_created,
        });
    });
    let added = with_state(|state| state.add());
    if let Some(Err(err)) = added {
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

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with_borrow_mut(|state| state.as_mut().map(f))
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

    /// Shows the menu at the cursor and returns whether Quit was picked.
    fn menu(&self) -> bool {
        let text = self
            .shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .text
            .clone();
        let label: Vec<u16> = text.encode_utf16().chain([0]).collect();
        // SAFETY: the menu is created, shown and destroyed here; the strings outlive the calls.
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return false;
            };
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(label.as_ptr()));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit mkc"));
            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            // The menu closes when the user clicks elsewhere only if mkc's window is in front.
            let _ = SetForegroundWindow(self.window);
            let picked = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                at.x,
                at.y,
                None,
                self.window,
                None,
            );
            let _ = PostMessageW(Some(self.window), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            picked.0 as usize == ID_QUIT
        }
    }
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_TRAY {
        // With NOTIFYICON_VERSION_4, the low word carries the event.
        let event = (lparam.0 & 0xFFFF) as u32;
        if event == WM_CONTEXTMENU || event == NIN_SELECT {
            let quit = with_state(|state| state.menu()).unwrap_or(false);
            if quit {
                with_state(|state| (state.on_quit)());
            }
        }
        return LRESULT(0);
    }
    if with_state(|state| state.taskbar_created == message).unwrap_or(false) {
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

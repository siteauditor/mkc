//! The Windows clipboard. A listener reports every change and tells mkc's own writes apart, so
//! text mkc writes is never sent back where it came from.
//!
//! Three checks mark a change as mkc's: the clipboard's owner is mkc's window, its sequence number
//! is the one mkc's write produced, or it carries mkc's private marker format.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{
    GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    MSG, PostThreadMessageW, RegisterClassExW, SendMessageW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
    WM_CLIPBOARDUPDATE, WM_QUIT, WNDCLASSEXW,
};
use windows::core::{PCWSTR, w};

/// A change to the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardChange {
    /// mkc wrote it.
    pub own: bool,
    /// The source asked to keep it out of clipboard history, as password managers do.
    pub sensitive: bool,
    /// Its text, read only for changes that are neither mkc's own nor sensitive.
    pub text: Option<String>,
    /// Why the text could not be read, when it should have been.
    pub unread: Option<String>,
}

/// Asks the clipboard thread to write text; lparam points to a `WriteRequest`.
const WM_WRITE_TEXT: u32 = WM_APP + 1;
/// Text longer than this is not read.
const TEXT_LIMIT: usize = 16 << 20;
/// How long to wait for another application to close the clipboard.
const OPEN_PATIENCE: Duration = Duration::from_secs(1);

struct WriteRequest {
    text: String,
    result: RefCell<Option<Result<()>>>,
}

/// A clipboard listener on its own thread, until dropped.
pub struct ClipboardListener {
    hwnd: isize,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl ClipboardListener {
    /// Starts listening, and returns the listener with the receiver of the changes it sees.
    pub fn start() -> Result<(Self, Receiver<ClipboardChange>)> {
        let (changes_tx, changes) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("mkc-clipboard".into())
            .spawn(move || run(changes_tx, ready_tx))
            .context("starting the clipboard thread")?;
        let (hwnd, thread_id) = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .context("the clipboard thread did not start")??;
        let listener = Self {
            hwnd,
            thread_id,
            thread: Some(thread),
        };
        Ok((listener, changes))
    }

    /// Makes `text` the clipboard's content, marked as mkc's.
    pub fn write_text(&self, text: &str) -> Result<()> {
        let request = WriteRequest {
            text: text.to_owned(),
            result: RefCell::new(None),
        };
        // SAFETY: SendMessageW returns only after the clipboard thread has handled the message,
        // so the request it points to outlives its use there.
        unsafe {
            SendMessageW(
                HWND(self.hwnd as *mut c_void),
                WM_WRITE_TEXT,
                Some(WPARAM(0)),
                Some(LPARAM(&raw const request as isize)),
            )
        };
        request
            .result
            .into_inner()
            .unwrap_or_else(|| Err(anyhow!("the clipboard thread did not answer")))
    }

    /// The clipboard's text, if it holds any.
    pub fn read_text(&self) -> Result<Option<String>> {
        let _open = open(None)?;
        read_unicode_text()
    }
}

impl Drop for ClipboardListener {
    fn drop(&mut self) {
        // SAFETY: the call takes no pointers.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct ListenerState {
    hwnd: HWND,
    changes: Sender<ClipboardChange>,
    /// The sequence number of mkc's latest write.
    own_sequence: u32,
    marker: u32,
    exclude: u32,
    history: u32,
}

thread_local! {
    static LISTENER: RefCell<Option<ListenerState>> = const { RefCell::new(None) };
}

fn run(changes: Sender<ClipboardChange>, ready: SyncSender<Result<(isize, u32)>>) {
    let hwnd = match create_window() {
        Ok(hwnd) => hwnd,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    // SAFETY: `hwnd` is this thread's live window.
    if let Err(err) = unsafe { AddClipboardFormatListener(hwnd) } {
        // SAFETY: as above; destroyed once.
        let _ = unsafe { DestroyWindow(hwnd) };
        let _ = ready.send(Err(anyhow!(err).context("listening for clipboard changes")));
        return;
    }
    LISTENER.with(|cell| {
        *cell.borrow_mut() = Some(ListenerState {
            hwnd,
            changes,
            own_sequence: 0,
            marker: register_format(w!("mkc.owner")),
            exclude: register_format(w!("ExcludeClipboardContentFromMonitorProcessing")),
            history: register_format(w!("CanIncludeInClipboardHistory")),
        });
    });
    // SAFETY: the call takes no pointers.
    let _ = ready.send(Ok((hwnd.0 as isize, unsafe { GetCurrentThreadId() })));

    let mut message = MSG::default();
    // SAFETY: `message` is a live MSG; 0 means WM_QUIT and -1 an error.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        // SAFETY: `message` came from GetMessageW.
        unsafe { DispatchMessageW(&message) };
    }
    // SAFETY: `hwnd` is this thread's live window, released once.
    unsafe {
        let _ = RemoveClipboardFormatListener(hwnd);
        let _ = DestroyWindow(hwnd);
    }
    LISTENER.with(|cell| cell.borrow_mut().take());
}

fn create_window() -> Result<HWND> {
    // SAFETY: a null name asks for this executable's own module.
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }?.into();
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: w!("mkc-clipboard"),
        ..Default::default()
    };
    // SAFETY: `class` is fully initialized; registering twice in one process fails harmlessly.
    let _ = unsafe { RegisterClassExW(&class) };
    // A message-only window: it never shows and exists to receive clipboard messages.
    // SAFETY: the class was registered above; the strings are static.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("mkc-clipboard"),
            w!("mkc"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )
    }
    .context("creating the clipboard window")?;
    Ok(hwnd)
}

fn register_format(name: PCWSTR) -> u32 {
    // SAFETY: `name` is a static NUL-terminated string.
    unsafe { RegisterClipboardFormatW(name) }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CLIPBOARDUPDATE => {
            with_listener(ListenerState::on_change);
            LRESULT(0)
        }
        WM_WRITE_TEXT => {
            // SAFETY: write_text sent a pointer to a WriteRequest that outlives this call.
            let request = unsafe { &*(lparam.0 as *const WriteRequest) };
            let mut result = Err(anyhow!("the clipboard listener is shutting down"));
            with_listener(|listener| result = listener.write(&request.text));
            *request.result.borrow_mut() = Some(result);
            LRESULT(0)
        }
        // SAFETY: default handling for every other message.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn with_listener(apply: impl FnOnce(&mut ListenerState)) {
    LISTENER.with(|cell| {
        if let Ok(mut listener) = cell.try_borrow_mut()
            && let Some(listener) = listener.as_mut()
        {
            apply(listener);
        }
    });
}

impl ListenerState {
    fn on_change(&mut self) {
        // SAFETY: the calls take no pointers.
        let (sequence, owner) = unsafe { (GetClipboardSequenceNumber(), GetClipboardOwner()) };
        let own = sequence == self.own_sequence
            || owner.is_ok_and(|owner| owner == self.hwnd)
            || available(self.marker);
        let mut change = ClipboardChange {
            own,
            sensitive: available(self.exclude),
            text: None,
            unread: None,
        };
        if !own {
            match open(Some(self.hwnd)) {
                Ok(_open) => {
                    change.sensitive |= self.history_forbidden();
                    if !change.sensitive {
                        match read_unicode_text() {
                            Ok(text) => change.text = text,
                            Err(err) => change.unread = Some(format!("{err:#}")),
                        }
                    }
                }
                Err(err) => change.unread = Some(format!("{err:#}")),
            }
        }
        let _ = self.changes.send(change);
    }

    /// Whether the source set `CanIncludeInClipboardHistory` to zero. The clipboard must be open.
    fn history_forbidden(&self) -> bool {
        if !available(self.history) {
            return false;
        }
        // SAFETY: the clipboard is open; the handle stays valid until it closes.
        let Ok(handle) = (unsafe { GetClipboardData(self.history) }) else {
            return false;
        };
        let memory = HGLOBAL(handle.0);
        // SAFETY: as above; the block is read only if it holds a whole DWORD.
        unsafe {
            if GlobalSize(memory) < size_of::<u32>() {
                return false;
            }
            let pointer = GlobalLock(memory).cast::<u32>();
            if pointer.is_null() {
                return false;
            }
            let allowed = pointer.read_unaligned();
            let _ = GlobalUnlock(memory);
            allowed == 0
        }
    }

    fn write(&mut self, text: &str) -> Result<()> {
        let open = open(Some(self.hwnd))?;
        // SAFETY: the clipboard is open by this thread's window.
        unsafe { EmptyClipboard() }.context("emptying the clipboard")?;
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.push(0);
        let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_ne_bytes()).collect();
        set_data(u32::from(CF_UNICODETEXT.0), &bytes)?;
        set_data(self.marker, &[1])?;
        drop(open);
        // SAFETY: the call takes no pointers.
        self.own_sequence = unsafe { GetClipboardSequenceNumber() };
        Ok(())
    }
}

/// The clipboard, open until dropped.
struct Open;

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this thread opened the clipboard.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Opens the clipboard, waiting up to `OPEN_PATIENCE` while another application holds it. Every
/// clipboard listener (clipboard managers, Windows' clipboard history, remote desktop clients)
/// reacts to the same change notification, so they take turns.
fn open(owner: Option<HWND>) -> Result<Open> {
    let deadline = Instant::now() + OPEN_PATIENCE;
    loop {
        // SAFETY: `owner`, if any, is a live window of this process.
        match unsafe { OpenClipboard(owner) } {
            Ok(()) => return Ok(Open),
            Err(err) if Instant::now() >= deadline => {
                bail!(
                    "the clipboard stayed busy for {} ms: {err}",
                    OPEN_PATIENCE.as_millis()
                )
            }
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn available(format: u32) -> bool {
    // SAFETY: the call takes no pointers.
    unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

/// The clipboard's `CF_UNICODETEXT`, if any. The clipboard must be open.
fn read_unicode_text() -> Result<Option<String>> {
    let format = u32::from(CF_UNICODETEXT.0);
    if !available(format) {
        return Ok(None);
    }
    // SAFETY: the clipboard is open; the handle stays valid until it closes.
    let handle = unsafe { GetClipboardData(format) }.context("reading the clipboard text")?;
    let memory = HGLOBAL(handle.0);
    // SAFETY: the block holds GlobalSize bytes and stays locked until GlobalUnlock.
    unsafe {
        let units = (GlobalSize(memory) / 2).min(TEXT_LIMIT);
        let pointer = GlobalLock(memory).cast::<u16>();
        if pointer.is_null() {
            let err = windows::core::Error::from_thread();
            bail!("the clipboard text could not be locked: {err}");
        }
        let slice = std::slice::from_raw_parts(pointer, units);
        let len = slice.iter().position(|&unit| unit == 0).unwrap_or(units);
        let text = String::from_utf16_lossy(&slice[..len]);
        let _ = GlobalUnlock(memory);
        Ok(Some(text))
    }
}

/// Puts `bytes` on the open clipboard as `format`.
fn set_data(format: u32, bytes: &[u8]) -> Result<()> {
    // SAFETY: allocating has no preconditions.
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }
        .context("allocating clipboard memory")?;
    // SAFETY: `memory` is a fresh block of `bytes.len()` bytes, locked while copying.
    unsafe {
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            let _ = GlobalFree(Some(memory));
            bail!("clipboard memory could not be locked");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(memory);
    }
    // On success the clipboard owns the memory; on failure it is still mkc's to free.
    // SAFETY: the clipboard is open and emptied by this thread's window.
    if let Err(err) = unsafe { SetClipboardData(format, Some(HANDLE(memory.0))) } {
        // SAFETY: the block was not handed over.
        let _ = unsafe { GlobalFree(Some(memory)) };
        return Err(anyhow!(err).context("setting clipboard data"));
    }
    Ok(())
}

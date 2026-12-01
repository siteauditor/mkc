//! The Windows clipboard. A listener reports every change, telling mkc's own apart, so a copy
//! mkc put there is never offered back where it came from.
//!
//! A peer's copy goes on the clipboard by delayed rendering: mkc names the formats and supplies
//! the data only when an app asks for one, which Windows signals with `WM_RENDERFORMAT`. The
//! listener then reports a [`Notice::Render`] and waits for [`ClipboardListener::paste`] with the
//! peer's data. A peer reading this machine's copy goes through [`read`], on any thread.
//!
//! Three checks mark a change as mkc's: the clipboard's owner is mkc's window, its sequence number
//! is the one mkc's write produced, or it carries mkc's private marker format.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use mkc_core::clipboard::{hdrop, html, image};
use mkc_proto::message::format;
use windows::Win32::Foundation::{
    GetLastError, GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, SetLastError,
    WIN32_ERROR, WPARAM,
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
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    MSG, PostMessageW, PostThreadMessageW, RegisterClassExW, SendMessageW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WM_DESTROYCLIPBOARD, WM_QUIT, WM_RENDERALLFORMATS,
    WM_RENDERFORMAT, WNDCLASSEXW,
};
use windows::core::{PCWSTR, w};

/// Copied files, on the wire: as Windows lists them, their paths.
const FILES: &str = mkc_proto::bundle::FORMAT;
/// The longest list of copied files read, in bytes.
const FILE_LIST_LIMIT: usize = 4 << 20;

/// A change to the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardChange {
    /// mkc wrote it.
    pub own: bool,
    /// The source asked to keep it out of clipboard history, as password managers do.
    pub sensitive: bool,
    /// The clipboard's sequence number after the change, which [`read`] checks.
    pub sequence: u32,
    /// The wire formats it can be read in, for changes that are neither mkc's nor sensitive.
    pub formats: Vec<&'static str>,
    /// Why it could not be looked at, when it should have been.
    pub unread: Option<String>,
}

/// What the clipboard thread reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Change(ClipboardChange),
    /// An app pastes mkc's offer in the wire `format`: answer with [`ClipboardListener::paste`].
    Render {
        paste: u64,
        format: &'static str,
    },
    /// Something went wrong that the user should hear about.
    Problem(String),
}

/// Asks the clipboard thread to write text; lparam points to a `WriteRequest`.
const WM_WRITE_TEXT: u32 = WM_APP + 1;
/// Tells the clipboard thread an offer is waiting in its channel.
const WM_OFFER: u32 = WM_APP + 2;
/// Text longer than this is not read.
const TEXT_LIMIT: usize = 16 << 20;
/// The largest bitmap read or written, decoded: 8K by 8K pixels at 32 bits.
const BITMAP_LIMIT: usize = 256 << 20;
/// How long to wait for another application to close the clipboard.
const OPEN_PATIENCE: Duration = Duration::from_secs(1);
/// How long an app's paste waits for the peer's data: a little longer than the engine waits, so
/// the engine's answer, even a refusal, comes first.
const RENDER_PATIENCE: Duration = Duration::from_secs(12);

struct WriteRequest {
    text: String,
    result: RefCell<Option<Result<()>>>,
}

/// A clipboard listener on its own thread, until dropped.
pub struct ClipboardListener {
    hwnd: isize,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    offers: Sender<Vec<String>>,
    answers: Sender<(u64, Option<Vec<u8>>)>,
}

impl ClipboardListener {
    /// Starts listening, and returns the listener with the receiver of what it reports.
    pub fn start() -> Result<(Self, Receiver<Notice>)> {
        let (notices_tx, notices) = mpsc::channel();
        let (offers, offers_rx) = mpsc::channel();
        let (answers, answers_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("mkc-clipboard".into())
            .spawn(move || run(notices_tx, offers_rx, answers_rx, ready_tx))
            .context("starting the clipboard thread")?;
        let (hwnd, thread_id) = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .context("the clipboard thread did not start")??;
        let listener = Self {
            hwnd,
            thread_id,
            thread: Some(thread),
            offers,
            answers,
        };
        Ok((listener, notices))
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

    /// Fills the clipboard with a peer's copy in these wire formats, rendered when pasted. It
    /// returns at once: the clipboard thread may be busy rendering an earlier paste.
    pub fn offer(&self, formats: Vec<String>) -> Result<()> {
        self.offers
            .send(formats)
            .map_err(|_| anyhow!("the clipboard thread stopped"))?;
        // SAFETY: the call takes no pointers; the window belongs to the clipboard thread.
        unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as *mut c_void)),
                WM_OFFER,
                WPARAM(0),
                LPARAM(0),
            )
        }
        .context("waking the clipboard thread")
    }

    /// Answers [`Notice::Render`] `paste` with the peer's data in its wire format, or fails it.
    pub fn paste(&self, paste: u64, data: Option<Vec<u8>>) {
        let _ = self.answers.send((paste, data));
    }

    /// The clipboard's text, if it holds any.
    pub fn read_text(&self) -> Result<Option<String>> {
        let _open = open(None)?;
        read_unicode_text(TEXT_LIMIT)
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

/// The clipboard formats mkc reads and writes beyond the predefined ones.
#[derive(Clone, Copy)]
struct Formats {
    marker: u32,
    exclude: u32,
    history: u32,
    html: u32,
    png: u32,
}

impl Formats {
    fn register() -> Self {
        Self {
            marker: register_format(w!("mkc.owner")),
            exclude: register_format(w!("ExcludeClipboardContentFromMonitorProcessing")),
            history: register_format(w!("CanIncludeInClipboardHistory")),
            html: register_format(w!("HTML Format")),
            png: register_format(w!("PNG")),
        }
    }

    /// The Windows formats a wire format is offered as, best first.
    fn offered_as(self, wire: &str) -> Vec<u32> {
        match wire {
            format::TEXT => vec![u32::from(CF_UNICODETEXT.0)],
            format::HTML => vec![self.html],
            // Apps that know PNG keep transparency; the rest read a bitmap.
            format::PNG => vec![self.png, u32::from(CF_DIB.0)],
            FILES => vec![u32::from(CF_HDROP.0)],
            _ => Vec::new(),
        }
    }

    /// The wire format a Windows format is rendered from.
    fn wire_of(self, native: u32) -> Option<&'static str> {
        match native {
            _ if native == u32::from(CF_UNICODETEXT.0) => Some(format::TEXT),
            _ if native == self.html => Some(format::HTML),
            _ if native == self.png || native == u32::from(CF_DIB.0) => Some(format::PNG),
            _ if native == u32::from(CF_HDROP.0) => Some(FILES),
            _ => None,
        }
    }

    /// The wire formats the clipboard can be read in now.
    fn available(self) -> Vec<&'static str> {
        let mut formats = Vec::new();
        if available(u32::from(CF_UNICODETEXT.0)) {
            formats.push(format::TEXT);
        }
        if available(self.html) {
            formats.push(format::HTML);
        }
        if [self.png, u32::from(CF_DIBV5.0), u32::from(CF_DIB.0)]
            .into_iter()
            .any(available)
        {
            formats.push(format::PNG);
        }
        if available(u32::from(CF_HDROP.0)) {
            formats.push(FILES);
        }
        formats
    }
}

struct ListenerState {
    hwnd: HWND,
    notices: Sender<Notice>,
    offers: Receiver<Vec<String>>,
    answers: Receiver<(u64, Option<Vec<u8>>)>,
    /// The sequence number of mkc's latest write.
    own_sequence: u32,
    formats: Formats,
    next_paste: u64,
    /// The peer data rendered for the current offer, by wire format, so an app asking for PNG
    /// and then a bitmap fetches the image once.
    rendered: Option<(&'static str, Vec<u8>)>,
}

thread_local! {
    static LISTENER: RefCell<Option<ListenerState>> = const { RefCell::new(None) };
}

fn run(
    notices: Sender<Notice>,
    offers: Receiver<Vec<String>>,
    answers: Receiver<(u64, Option<Vec<u8>>)>,
    ready: SyncSender<Result<(isize, u32)>>,
) {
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
            notices,
            offers,
            answers,
            own_sequence: 0,
            formats: Formats::register(),
            next_paste: 0,
            rendered: None,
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
    // SAFETY: `hwnd` is this thread's live window, released once. Destroying it while it owns
    // the clipboard sends WM_RENDERALLFORMATS, which the window procedure still handles.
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
        WM_OFFER => {
            with_listener(ListenerState::take_offers);
            LRESULT(0)
        }
        WM_RENDERFORMAT => {
            let native = u32::try_from(wparam.0).unwrap_or(0);
            with_listener(|listener| listener.render(native));
            LRESULT(0)
        }
        WM_RENDERALLFORMATS => {
            with_listener(ListenerState::abandon);
            LRESULT(0)
        }
        WM_DESTROYCLIPBOARD => {
            with_listener(|listener| listener.rendered = None);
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
            || available(self.formats.marker);
        let mut change = ClipboardChange {
            own,
            sensitive: available(self.formats.exclude),
            sequence,
            formats: Vec::new(),
            unread: None,
        };
        if !own {
            match open(Some(self.hwnd)) {
                Ok(_open) => {
                    change.sensitive |= self.history_forbidden();
                    if !change.sensitive {
                        change.formats = self.formats.available();
                    }
                }
                Err(err) => change.unread = Some(format!("{err:#}")),
            }
        }
        let _ = self.notices.send(Notice::Change(change));
    }

    /// Whether the source set `CanIncludeInClipboardHistory` to zero. The clipboard must be open.
    fn history_forbidden(&self) -> bool {
        if !available(self.formats.history) {
            return false;
        }
        // SAFETY: the clipboard is open; the handle stays valid until it closes.
        let Ok(handle) = (unsafe { GetClipboardData(self.formats.history) }) else {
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
        set_data(u32::from(CF_UNICODETEXT.0), &utf16z(text))?;
        set_data(self.formats.marker, &[1])?;
        drop(open);
        // SAFETY: the call takes no pointers.
        self.own_sequence = unsafe { GetClipboardSequenceNumber() };
        Ok(())
    }

    /// Takes the latest offer waiting in the channel; earlier ones are already stale.
    fn take_offers(&mut self) {
        let Some(formats) = self.offers.try_iter().last() else {
            return;
        };
        if let Err(err) = self.offer(&formats) {
            let _ = self.notices.send(Notice::Problem(format!(
                "could not put a peer's copy on the clipboard: {err:#}"
            )));
        }
    }

    fn offer(&mut self, formats: &[String]) -> Result<()> {
        let open = open(Some(self.hwnd))?;
        // SAFETY: the clipboard is open by this thread's window, which becomes its owner.
        unsafe { EmptyClipboard() }.context("emptying the clipboard")?;
        self.rendered = None;
        for native in formats
            .iter()
            .flat_map(|wire| self.formats.offered_as(wire))
        {
            promise(native)?;
        }
        set_data(self.formats.marker, &[1])?;
        drop(open);
        // SAFETY: the call takes no pointers.
        self.own_sequence = unsafe { GetClipboardSequenceNumber() };
        Ok(())
    }

    /// An app pastes `native` from mkc's offer: fetch the peer's data and hand it over. The app
    /// waits meanwhile; without data it gets none.
    fn render(&mut self, native: u32) {
        let Some(wire) = self.formats.wire_of(native) else {
            return;
        };
        let data = match &self.rendered {
            Some((done, data)) if *done == wire => Some(data.clone()),
            _ => self.fetch(wire),
        };
        let Some(data) = data else {
            return;
        };
        self.rendered = Some((wire, data.clone()));
        let converted = match native {
            _ if native == u32::from(CF_UNICODETEXT.0) => {
                Ok(utf16z(&String::from_utf8_lossy(&data)))
            }
            _ if native == self.formats.html => {
                Ok(html::to_windows(&String::from_utf8_lossy(&data)))
            }
            _ if native == u32::from(CF_DIB.0) => image::png_to_dib(&data, BITMAP_LIMIT),
            // Copied files come as the paths they were unpacked to.
            _ if native == u32::from(CF_HDROP.0) => Ok(hdrop::from_paths_text(&data)),
            _ => Ok(data),
        };
        // While rendering, the clipboard is already open for the app that asked.
        if let Err(err) = converted.and_then(|bytes| set_data(native, &bytes)) {
            let _ = self.notices.send(Notice::Problem(format!(
                "could not paste a peer's copy: {err:#}"
            )));
        }
    }

    /// Asks for the peer's data in `wire` and waits for it.
    fn fetch(&mut self, wire: &'static str) -> Option<Vec<u8>> {
        self.next_paste += 1;
        let paste = self.next_paste;
        // Answers to earlier pastes that gave up are stale.
        while self.answers.try_recv().is_ok() {}
        self.notices
            .send(Notice::Render {
                paste,
                format: wire,
            })
            .ok()?;
        let deadline = Instant::now() + RENDER_PATIENCE;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            match self.answers.recv_timeout(left) {
                Ok((answered, data)) if answered == paste => return data,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    /// mkc is closing while its offer is on the clipboard: empty it, rather than leave formats
    /// nobody can render.
    fn abandon(&mut self) {
        let Ok(open) = open(Some(self.hwnd)) else {
            return;
        };
        // SAFETY: the calls take no pointers; the clipboard is open by this thread's window.
        unsafe {
            if GetClipboardOwner().is_ok_and(|owner| owner == self.hwnd) {
                let _ = EmptyClipboard();
            }
        }
        drop(open);
    }
}

/// Reads the clipboard in the wire `format`, if it still holds change `sequence`, refusing more
/// than `limit` bytes. It may run on any thread, and waits for the app that copied it if that
/// app renders late.
pub fn read(sequence: u32, wire: &str, limit: usize) -> Result<Vec<u8>> {
    // One read at a time: reads that came together would compete for the app that copied,
    // which renders on request.
    static READING: Mutex<()> = Mutex::new(());
    let _reading = READING.lock().unwrap_or_else(PoisonError::into_inner);
    let _open = open(None)?;
    // SAFETY: the call takes no pointers. The clipboard is open, so it cannot change meanwhile.
    let current = unsafe { GetClipboardSequenceNumber() };
    ensure!(current == sequence, "the clipboard changed since that copy");
    let formats = Formats::register();
    let data = match wire {
        format::TEXT => read_unicode_text(limit)?
            .context("the copy holds no text")?
            .into_bytes(),
        format::HTML => {
            let block = read_global(formats.html, limit.saturating_add(1024))?
                .context("the copy holds no formatted text")?;
            html::from_windows(&block)
                .context("the formatted text is malformed")?
                .into_bytes()
        }
        format::PNG => {
            // Apps that care about transparency offer PNG. Otherwise the plain bitmap is read
            // first: Windows synthesizes either from the other, and lays out its own CF_DIBV5
            // less predictably.
            if let Some(png) = read_global(formats.png, limit)? {
                png
            } else {
                let dib = match read_global(u32::from(CF_DIB.0), BITMAP_LIMIT)? {
                    Some(dib) => dib,
                    None => read_global(u32::from(CF_DIBV5.0), BITMAP_LIMIT)?
                        .context("the copy holds no image")?,
                };
                image::dib_to_png(&dib)?
            }
        }
        FILES => {
            let block = read_global(u32::from(CF_HDROP.0), FILE_LIST_LIMIT)?
                .context("the copy holds no files")?;
            hdrop::paths_text(&block)?
        }
        other => bail!("mkc does not read {other}"),
    };
    ensure!(
        data.len() <= limit,
        "the copy is larger than the {} MB limit",
        limit >> 20
    );
    Ok(data)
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

/// Text as `CF_UNICODETEXT` holds it: UTF-16 with a closing NUL.
fn utf16z(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_ne_bytes)
        .collect()
}

/// The clipboard's `CF_UNICODETEXT`, if any, up to `limit` bytes of UTF-16. The clipboard must
/// be open.
fn read_unicode_text(limit: usize) -> Result<Option<String>> {
    let format = u32::from(CF_UNICODETEXT.0);
    if !available(format) {
        return Ok(None);
    }
    // SAFETY: the clipboard is open; the handle stays valid until it closes.
    let handle = unsafe { GetClipboardData(format) }.context("reading the clipboard text")?;
    let memory = HGLOBAL(handle.0);
    // SAFETY: the block holds GlobalSize bytes and stays locked until GlobalUnlock.
    unsafe {
        let units = (GlobalSize(memory) / 2).min(limit / 2);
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

/// The clipboard's data in `format`, if it holds any, refusing more than `limit` bytes. The
/// clipboard must be open.
fn read_global(format: u32, limit: usize) -> Result<Option<Vec<u8>>> {
    if !available(format) {
        return Ok(None);
    }
    // SAFETY: the clipboard is open; the handle stays valid until it closes.
    let Ok(handle) = (unsafe { GetClipboardData(format) }) else {
        return Ok(None);
    };
    let memory = HGLOBAL(handle.0);
    // SAFETY: the block holds GlobalSize bytes and stays locked until GlobalUnlock.
    unsafe {
        let size = GlobalSize(memory);
        ensure!(
            size <= limit,
            "the copy is larger than the {} MB limit",
            limit >> 20
        );
        let pointer = GlobalLock(memory).cast::<u8>();
        if pointer.is_null() {
            let err = windows::core::Error::from_thread();
            bail!("the clipboard data could not be locked: {err}");
        }
        let bytes = std::slice::from_raw_parts(pointer, size).to_vec();
        let _ = GlobalUnlock(memory);
        Ok(Some(bytes))
    }
}

/// Names `format` on the open, emptied clipboard without data: Windows asks for it with
/// `WM_RENDERFORMAT` when an app pastes it.
fn promise(format: u32) -> Result<()> {
    // SAFETY: the calls take no pointers. A promise returns no handle even when it succeeds, so
    // only the thread's error code tells.
    unsafe {
        SetLastError(WIN32_ERROR(0));
        if SetClipboardData(format, None).is_err() && GetLastError() != WIN32_ERROR(0) {
            let err = windows::core::Error::from_thread();
            bail!("offering clipboard format {format}: {err}");
        }
    }
    Ok(())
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
    // SAFETY: the clipboard is open by this thread's window, or is being rendered for an app.
    if let Err(err) = unsafe { SetClipboardData(format, Some(HANDLE(memory.0))) } {
        // SAFETY: the block was not handed over.
        let _ = unsafe { GlobalFree(Some(memory)) };
        return Err(anyhow!(err).context("setting clipboard data"));
    }
    Ok(())
}

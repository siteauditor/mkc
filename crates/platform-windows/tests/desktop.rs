//! The hooks, the injector and the clipboard against a real Windows desktop, as GitHub's Windows
//! runners provide. Input injected without mkc's mark stands in for the user's own.

#![cfg(windows)]

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use mkc_core::clipboard::image;
use mkc_core::input::{InputEvent, PointerButton};
use mkc_core::layout::Edge;
use mkc_platform_windows::clipboard::{self, ClipboardChange, ClipboardListener, Notice};
use mkc_platform_windows::clipboard_helper::{self, FromHelper, Helper};
use mkc_platform_windows::display;
use mkc_platform_windows::hook::{HookEvent, Hooks, Mode};
use mkc_platform_windows::inject::Injector;
use mkc_proto::HidUsage;
use mkc_proto::message::format;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// The tests share one keyboard, mouse and clipboard, so they take turns.
fn desktop() -> MutexGuard<'static, ()> {
    static DESKTOP: Mutex<()> = Mutex::new(());
    display::use_physical_pixels();
    DESKTOP.lock().unwrap_or_else(PoisonError::into_inner)
}

fn foreign(input: INPUT) {
    // SAFETY: one valid INPUT structure, with its size.
    let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    assert_eq!(sent, 1, "SendInput refused the event");
}

fn foreign_key(scan: u16, pressed: bool) {
    let up = if pressed {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };
    foreign(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: KEYEVENTF_SCANCODE | up,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    });
}

fn foreign_mouse(dx: i32, data: u32, flags: MOUSE_EVENT_FLAGS) {
    foreign(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy: 0,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    });
}

/// Input events reported within `wait`, until `count` have arrived.
fn reported(hook_events: &Receiver<HookEvent>, count: usize, wait: Duration) -> Vec<InputEvent> {
    let deadline = Instant::now() + wait;
    let mut events = Vec::new();
    while events.len() < count
        && let Some(left) = deadline.checked_duration_since(Instant::now())
    {
        match hook_events.recv_timeout(left) {
            Ok(HookEvent::Input(event)) => events.push(event),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    events
}

fn key(key: HidUsage, pressed: bool) -> InputEvent {
    InputEvent::Key { key, pressed }
}

fn cursor() -> (i32, i32) {
    let mut at = POINT::default();
    // SAFETY: `at` is a live POINT.
    unsafe { GetCursorPos(&mut at) }.expect("reading the cursor position");
    (at.x, at.y)
}

fn park() -> (i32, i32) {
    display::monitors()
        .first()
        .expect("the session has a monitor")
        .center()
}

#[test]
fn hooks_swallow_and_report_the_users_input_while_remote() {
    let _desktop = desktop();
    let (_hooks, events) = Hooks::start(Mode::Remote { park: park() }).expect("starting the hooks");
    foreign_key(0x1E, true);
    foreign_key(0x1E, false);
    foreign_mouse(0, 120, MOUSEEVENTF_WHEEL);
    foreign_mouse(0, 0, MOUSEEVENTF_LEFTDOWN);
    foreign_mouse(0, 0, MOUSEEVENTF_LEFTUP);
    foreign_mouse(25, 0, MOUSEEVENTF_MOVE);
    let events = reported(&events, 6, Duration::from_secs(3));

    for expected in [
        key(HidUsage::KEY_A, true),
        key(HidUsage::KEY_A, false),
        InputEvent::ScrollDiscrete {
            x120: 0,
            y120: -120,
        },
        InputEvent::Button {
            button: PointerButton::Left,
            pressed: true,
        },
        InputEvent::Button {
            button: PointerButton::Left,
            pressed: false,
        },
    ] {
        assert!(
            events.contains(&expected),
            "{expected:?} missing from {events:?}"
        );
    }
    // Pointer speed and acceleration scale relative moves, so only the direction is certain.
    assert!(
        events
            .iter()
            .any(|event| matches!(event, InputEvent::PointerMotion { dx, .. } if *dx > 0.0)),
        "no rightward motion in {events:?}"
    );
}

#[test]
fn a_push_past_an_edge_crosses_at_once() {
    let _desktop = desktop();
    let leftmost = display::monitors()
        .into_iter()
        .min_by_key(|monitor| monitor.left)
        .expect("the session has a monitor");
    display::warp_cursor((leftmost.left + 2, leftmost.top + 100)).expect("placing the cursor");
    let (_hooks, events) = Hooks::start(Mode::Watch {
        edges: vec![Edge::Left],
    })
    .expect("starting the hooks");
    // One move that would take the pointer well past the edge, as a hand pushing does. Windows
    // holds the cursor on the edge; the hook must report the push itself, not wait for a later
    // move that lands exactly on the edge pixel.
    foreign_mouse(-40, 0, MOUSEEVENTF_MOVE);
    let deadline = Instant::now() + Duration::from_secs(3);
    let (edge, at) = loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("no push past the edge was reported");
        match events.recv_timeout(left) {
            Ok(HookEvent::Edge { edge, at }) => break (edge, at),
            Ok(_) => {}
            Err(_) => panic!("no push past the edge was reported"),
        }
    };
    assert_eq!(edge, Edge::Left);
    assert_eq!(at, (leftmost.left, leftmost.top + 100));
}

#[test]
fn mkcs_own_input_passes_the_hooks_unreported() {
    let _desktop = desktop();
    let (_hooks, events) = Hooks::start(Mode::Remote { park: park() }).expect("starting the hooks");
    let mut injector = Injector::new();
    injector.send(key(HidUsage::SHIFT_LEFT, true)).unwrap();
    injector.send(key(HidUsage::SHIFT_LEFT, false)).unwrap();
    injector
        .send(InputEvent::ScrollDiscrete { x120: 0, y120: 120 })
        .unwrap();
    // A key of the user's afterwards shows the hooks have handled everything before it.
    foreign_key(0x1F, true);
    foreign_key(0x1F, false);
    let events = reported(&events, 2, Duration::from_secs(3));
    assert_eq!(
        events,
        [key(HidUsage::KEY_S, true), key(HidUsage::KEY_S, false)]
    );
}

#[test]
fn the_injector_places_the_cursor_exactly() {
    let _desktop = desktop();
    let monitor = *display::monitors()
        .first()
        .expect("the session has a monitor");
    let start = (monitor.left + 100, monitor.top + 100);
    display::warp_cursor(start).expect("placing the cursor");
    let mut injector = Injector::new();
    injector
        .send(InputEvent::PointerMotion { dx: 37.0, dy: 21.0 })
        .unwrap();
    // Fractions carry over: two half pixels make one.
    for _ in 0..2 {
        injector
            .send(InputEvent::PointerMotion { dx: 0.5, dy: 0.0 })
            .unwrap();
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(cursor(), (start.0 + 38, start.1 + 21));
}

/// The next change, mkc's own or another app's as `own` says, skipping the rest.
fn next_change(notices: &Receiver<Notice>, own: bool) -> ClipboardChange {
    loop {
        match notices.recv_timeout(Duration::from_secs(5)).unwrap() {
            Notice::Change(change) if change.own == own => return change,
            _ => {}
        }
    }
}

#[test]
fn the_clipboard_tells_its_own_writes_from_other_apps() {
    let _desktop = desktop();
    let (clipboard, notices) = ClipboardListener::start().expect("starting the clipboard listener");
    clipboard.write_text("written by mkc").unwrap();
    let change = next_change(&notices, true);
    assert!(change.formats.is_empty(), "{change:?}");

    another_app_writes("written by another app");
    let change = next_change(&notices, false);
    assert_eq!(change.formats, [format::TEXT], "{change:?}");
    assert!(!change.sensitive);
    let text = clipboard::read(change.sequence, format::TEXT, 1 << 20).unwrap();
    assert_eq!(text, b"written by another app");
    assert_eq!(
        clipboard.read_text().unwrap().as_deref(),
        Some("written by another app")
    );
    // A read for an earlier change is refused, whatever the clipboard holds now.
    assert!(clipboard::read(change.sequence.wrapping_sub(1), format::TEXT, 1 << 20).is_err());
}

/// Runs a Windows PowerShell script in another process, with its output captured.
fn powershell(script: &str) -> std::process::Child {
    Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("starting PowerShell")
}

fn output(child: std::process::Child) -> String {
    let output = child.wait_with_output().expect("waiting for PowerShell");
    assert!(
        output.status.success(),
        "PowerShell failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Waits for the listener to ask for the peer's data in `wire`, and gives it `data`.
fn render(clipboard: &ClipboardListener, notices: &Receiver<Notice>, wire: &str, data: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("no app asked for the offer");
        match notices.recv_timeout(left) {
            Ok(Notice::Render { paste, format }) => {
                assert_eq!(format, wire);
                clipboard.paste(paste, Some(data.to_vec()));
                return;
            }
            Ok(_) => {}
            Err(err) => panic!("no app asked for the offer: {err}"),
        }
    }
}

/// A three by two image, red in its top left corner, as a PNG.
fn small_png() -> Vec<u8> {
    let mut dib = Vec::new();
    for field in [40u32, 3, 2] {
        dib.extend_from_slice(&field.to_le_bytes());
    }
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&24u16.to_le_bytes());
    dib.extend_from_slice(&[0; 24]);
    // Bottom-up rows of nine bytes, padded to twelve; the top row starts with red.
    dib.extend_from_slice(&[0; 12]);
    dib.extend_from_slice(&[0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    image::dib_to_png(&dib).unwrap()
}

#[test]
fn a_peers_copy_reaches_another_app_only_when_it_pastes() {
    let _desktop = desktop();
    let (clipboard, notices) = ClipboardListener::start().expect("starting the clipboard listener");
    let formats = [format::TEXT, format::HTML, format::PNG].map(String::from);
    clipboard.offer(formats.to_vec()).unwrap();
    next_change(&notices, true);

    let reader = powershell("Get-Clipboard -Raw");
    render(&clipboard, &notices, format::TEXT, b"copied on a peer");
    assert_eq!(output(reader), "copied on a peer");

    let reader = powershell(
        "Add-Type -AssemblyName System.Windows.Forms; \
         [System.Windows.Forms.Clipboard]::GetText([System.Windows.Forms.TextDataFormat]::Html)",
    );
    render(&clipboard, &notices, format::HTML, b"<b>bold</b> text");
    let html = output(reader);
    assert!(html.contains("StartFragment:"), "{html}");
    assert!(html.contains("<b>bold</b> text"), "{html}");

    let reader = powershell(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $image = [System.Windows.Forms.Clipboard]::GetImage(); \
         $red = $image.GetPixel(0, 0); \
         \"$($image.Width)x$($image.Height) $($red.R),$($red.G),$($red.B)\"",
    );
    render(&clipboard, &notices, format::PNG, &small_png());
    assert_eq!(output(reader), "3x2 255,0,0");
}

#[test]
fn an_image_another_app_copies_is_read_as_a_png() {
    let _desktop = desktop();
    let (_clipboard, notices) =
        ClipboardListener::start().expect("starting the clipboard listener");
    output(powershell(
        "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; \
         $image = New-Object System.Drawing.Bitmap 3, 2; \
         $image.SetPixel(0, 0, [System.Drawing.Color]::FromArgb(255, 0, 0)); \
         [System.Windows.Forms.Clipboard]::SetImage($image)",
    ));
    // .NET sets the clipboard in two steps, offering the image and then rendering it, so the
    // change that counts is the last one.
    let mut changes = vec![next_change(&notices, false)];
    while let Ok(notice) = notices.recv_timeout(Duration::from_secs(1)) {
        if let Notice::Change(change) = notice
            && !change.own
        {
            changes.push(change);
        }
    }
    let change = changes.last().expect("a change");
    assert!(change.formats.contains(&format::PNG), "{changes:?}");
    let png = clipboard::read(change.sequence, format::PNG, 1 << 20)
        .unwrap_or_else(|err| panic!("{err:#}, after the changes {changes:?}"));
    let (width, height, rgba) = image::decode_png(&png, 1 << 20).unwrap();
    assert_eq!((width, height), (3, 2));
    assert_eq!(&rgba[..4], [255, 0, 0, 255]);
}

/// Writes text the way another application does: from another process, through Windows' own
/// clip.exe. A writer inside the test process would not do, because within one process Windows
/// can hand the reader the writer's own memory, which goes away with the writer's window.
fn another_app_writes(text: &str) {
    let mut clip = Command::new("clip.exe")
        .stdin(Stdio::piped())
        .spawn()
        .expect("starting clip.exe");
    clip.stdin
        .take()
        .expect("clip.exe's input")
        .write_all(text.as_bytes())
        .expect("writing to clip.exe");
    assert!(clip.wait().expect("waiting for clip.exe").success());
}

#[test]
fn this_process_reads_the_input_desktop() {
    // A user's process opens the signed-in desktop, "Default"; only the system account opens
    // "Winlogon", the lock screen's and admin prompts'.
    let name = mkc_platform_windows::desktop::input_name();
    assert!(name.is_some(), "the input desktop could not be opened");
    let desktop = mkc_platform_windows::desktop::InputDesktop::open().unwrap();
    assert_eq!(Some(desktop.name()), name.as_deref());
}

#[test]
fn a_pipe_tells_an_elevated_client_from_others() {
    use std::os::windows::io::AsRawHandle;

    use mkc_platform_windows::security::{
        PipeSecurity, is_elevated, pipe_client_privileged, user_sid,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let name = format!(r"\\.\pipe\mkc-test-{}", std::process::id());
        // The service's access list, with this user as the session's.
        let security = PipeSecurity::system_agent(Some(&user_sid().unwrap())).unwrap();
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(true)
            .reject_remote_clients(true);
        // SAFETY: the attributes live until the pipe is made.
        let server =
            unsafe { options.create_with_security_attributes_raw(&name, security.attributes()) }
                .unwrap();
        let mut client = ClientOptions::new().open(&name).unwrap();
        server.connect().await.unwrap();
        client.write_all(b"x").await.unwrap();
        let mut server = server;
        let mut byte = [0u8; 1];
        server.read_exact(&mut byte).await.unwrap();
        // GitHub's runners run elevated; a developer's terminal usually not. Either way the
        // check must agree with this process's own elevation.
        let privileged = pipe_client_privileged(server.as_raw_handle() as isize);
        assert_eq!(privileged, is_elevated());
    });
}

/// The next report that `wanted` picks, skipping the rest.
fn next_report<T>(
    reports: &Receiver<FromHelper>,
    patience: Duration,
    wanted: impl Fn(FromHelper) -> Option<T>,
) -> T {
    let deadline = Instant::now() + patience;
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("the helper did not report it in time");
        let report = reports
            .recv_timeout(left)
            .expect("the helper did not report it in time");
        if let Some(found) = wanted(report) {
            return found;
        }
    }
}

#[test]
fn the_clipboard_helper_carries_copied_files_both_ways() {
    let _desktop = desktop();
    let files = mkc_proto::bundle::FORMAT;
    // The helper's standard input and output, as pipes.
    let (helper_input, to_helper) = std::io::pipe().unwrap();
    let (from_helper, helper_output) = std::io::pipe().unwrap();
    let server = std::thread::spawn(move || clipboard_helper::serve(helper_input, helper_output));
    let (helper, reports) = Helper::connect(to_helper, from_helper);
    let file = std::env::temp_dir().join(format!("mkc-helper-{}.txt", std::process::id()));
    std::fs::write(&file, "copied").unwrap();
    let path = file.display().to_string();

    // Another app copies a file, as Explorer does: the helper reports files, and reads the path.
    output(powershell(&format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $files = New-Object System.Collections.Specialized.StringCollection; \
         [void]$files.Add('{path}'); \
         [System.Windows.Forms.Clipboard]::SetFileDropList($files)"
    )));
    let mut sequence = next_report(&reports, Duration::from_secs(10), |report| match report {
        FromHelper::Change {
            own: false,
            sequence,
            formats,
            ..
        } if formats.iter().any(|format| format == files) => Some(sequence),
        _ => None,
    });
    // .NET sets the clipboard in two steps, so the change that counts is the last one.
    while let Ok(report) = reports.recv_timeout(Duration::from_secs(1)) {
        if let FromHelper::Change {
            own: false,
            sequence: later,
            ..
        } = report
        {
            sequence = later;
        }
    }
    helper.read(1, sequence, files, 1 << 20).unwrap();
    let read = next_report(&reports, Duration::from_secs(10), |report| match report {
        FromHelper::Read {
            read: 1,
            data,
            error,
        } => Some(data.ok_or(error)),
        _ => None,
    });
    assert_eq!(read, Ok(path.clone().into_bytes()));

    // A peer's files are offered; another app pastes them, and the helper is asked for them.
    helper.offer(vec![files.to_owned()]).unwrap();
    next_report(&reports, Duration::from_secs(10), |report| match report {
        FromHelper::Change { own: true, .. } => Some(()),
        _ => None,
    });
    let reader = powershell(
        "Add-Type -AssemblyName System.Windows.Forms; \
         [System.Windows.Forms.Clipboard]::GetFileDropList() -join ';'",
    );
    let paste = next_report(&reports, Duration::from_secs(30), |report| match report {
        FromHelper::Render { paste, format } => {
            assert_eq!(format, files);
            Some(paste)
        }
        _ => None,
    });
    helper.paste(paste, Some(path.clone().into_bytes()));
    assert_eq!(output(reader), path);

    // Without its input, the helper ends.
    drop(helper);
    server.join().unwrap().unwrap();
    std::fs::remove_file(file).unwrap();
}

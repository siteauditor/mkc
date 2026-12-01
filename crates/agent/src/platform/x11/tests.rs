//! The X11 backend against a real X server: Xvfb, started for each test on a display of its own.
//! Without Xvfb installed the tests pass without running, saying so.

use std::path::Path;
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};

use mkc_core::input::InputEvent;
use mkc_core::layout::Edge;
use mkc_platform_linux::x11::X11;
use mkc_proto::HidUsage;
use tokio::sync::mpsc::UnboundedReceiver;

use super::super::{Command, Event, Options, Platform};
use super::start_on;

/// An Xvfb server, ended on drop.
struct Xvfb {
    child: Child,
    display: String,
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Starts Xvfb with one 1920×1080 screen on display `number`, or `None` without Xvfb.
fn xvfb(number: u32) -> Option<Xvfb> {
    xvfb_sized(number, "1920x1080x24")
}

/// Starts Xvfb with one screen of `size`, such as `1920x1080x24`, on display `number`.
fn xvfb_sized(number: u32, size: &str) -> Option<Xvfb> {
    let display = format!(":{number}");
    let child = Process::new("Xvfb")
        // Without -noreset, Xvfb resets whenever its last client leaves, as the readiness check
        // below does, and drops whoever connects meanwhile.
        .args([
            &display,
            "-screen",
            "0",
            size,
            "-nolisten",
            "tcp",
            "-noreset",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(child) = child else {
        eprintln!("Xvfb is not installed: skipping the X11 test");
        return None;
    };
    let server = Xvfb { child, display };
    let socket = format!("/tmp/.X11-unix/X{number}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !Path::new(&socket).exists() {
        assert!(Instant::now() < deadline, "Xvfb did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The socket appears a moment before the server takes connections.
    while X11::connect_to(Some(&server.display)).is_err() {
        assert!(Instant::now() < deadline, "Xvfb takes no connections");
        std::thread::sleep(Duration::from_millis(20));
    }
    Some(server)
}

/// A display number unlikely to be taken, different for each test.
fn display_number(test: u32) -> u32 {
    90 + (std::process::id() % 400) * 8 + test
}

fn options() -> Options {
    Options {
        edges: vec![Edge::Right],
        receive_only: false,
        follow_desktop: false,
    }
}

/// The next event the backend reports, skipping problems, within two seconds.
async fn next(events: &mut UnboundedReceiver<Event>) -> Event {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("no event within 2 s")
            .expect("the backend stopped");
        if !matches!(event, Event::Problem(_)) {
            return event;
        }
    }
}

/// Lets the backend carry out what was sent.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn another_machine_places_the_pointer_and_leaves_by_the_edge() {
    let Some(server) = xvfb(display_number(0)) else {
        return;
    };
    let Platform {
        commands,
        mut events,
        monitors,
        ..
    } = start_on(&options(), Some(server.display.clone()))
        .await
        .unwrap();
    assert_eq!((monitors[0].width, monitors[0].height), (1920, 1080));
    let user = X11::connect_to(Some(&server.display)).unwrap();

    commands
        .send(Command::Enter {
            edge: Edge::Left,
            fraction: 0.5,
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        })
        .unwrap();
    commands
        .send(Command::Inject(InputEvent::PointerMotion {
            dx: 100.0,
            dy: -40.0,
        }))
        .unwrap();
    settle().await;
    let (x, y) = user.pointer().unwrap();
    assert!(
        (100..=102).contains(&x) && (498..=502).contains(&y),
        "at ({x}, {y})"
    );

    // Motion past the left edge stops there and hands the pointer back.
    commands
        .send(Command::Inject(InputEvent::PointerMotion {
            dx: -400.0,
            dy: 0.0,
        }))
        .unwrap();
    match next(&mut events).await {
        Event::PointerExit {
            edge: Edge::Left,
            fraction,
        } => assert!((fraction - 500.0 / 1080.0).abs() < 0.01, "{fraction}"),
        other => panic!("expected an exit, got {other:?}"),
    }
    assert_eq!(user.pointer().unwrap().0, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_past_a_watched_edge_is_a_crossing_and_input_is_captured() {
    let Some(server) = xvfb(display_number(1)) else {
        return;
    };
    let Platform {
        commands,
        mut events,
        ..
    } = start_on(&options(), Some(server.display.clone()))
        .await
        .unwrap();
    let user = X11::connect_to(Some(&server.display)).unwrap();
    commands.send(Command::Watch(vec![Edge::Right])).unwrap();
    settle().await;

    // The user's mouse reaches the right edge and keeps pushing.
    user.place((1919, 540)).unwrap();
    settle().await;
    user.nudge(8, 0).unwrap();
    match next(&mut events).await {
        Event::EdgeHit {
            edge: Edge::Right,
            fraction,
            ..
        } => assert!((fraction - 0.5).abs() < 0.01, "{fraction}"),
        other => panic!("expected a crossing, got {other:?}"),
    }

    // Captured: the pointer hides and parks, and input becomes events.
    commands
        .send(Command::Capture { edge: Edge::Right })
        .unwrap();
    settle().await;
    assert_eq!(user.pointer().unwrap(), (960, 540), "parked in the middle");
    user.nudge(3, 2).unwrap();
    match next(&mut events).await {
        Event::Input(InputEvent::PointerMotion { dx, dy }) => {
            assert!(dx > 0.0 && dy > 0.0, "({dx}, {dy})");
        }
        other => panic!("expected motion, got {other:?}"),
    }
    settle().await;
    assert_eq!(user.pointer().unwrap(), (960, 540), "parked again");
    user.key(HidUsage::KEY_A, true).unwrap();
    user.key(HidUsage::KEY_A, false).unwrap();
    assert_eq!(
        next(&mut events).await,
        Event::Input(InputEvent::Key {
            key: HidUsage::KEY_A,
            pressed: true
        })
    );
    assert_eq!(
        next(&mut events).await,
        Event::Input(InputEvent::Key {
            key: HidUsage::KEY_A,
            pressed: false
        })
    );

    // Back: the pointer returns beside where it left, and the grab is gone.
    commands
        .send(Command::Uncapture {
            edge: Edge::Right,
            fraction: 0.25,
        })
        .unwrap();
    settle().await;
    let (x, y) = user.pointer().unwrap();
    assert!(x >= 1915 && (268..=272).contains(&y), "at ({x}, {y})");
    user.grab().expect("the grab was released");
    user.ungrab().unwrap();
}

/// Another program's clipboard, on a connection of its own, driven by hand.
struct OtherApp {
    x: X11,
    clipboard: mkc_platform_linux::x11::Clipboard,
}

impl OtherApp {
    fn new(display: &str) -> Self {
        let x = X11::connect_to(Some(display)).unwrap();
        let clipboard = mkc_platform_linux::x11::Clipboard::new(&x).unwrap();
        Self { x, clipboard }
    }

    /// Handles X events for a while, answering pastes of its copy with `copy`, and returns what
    /// its clipboard reported.
    async fn pump(&mut self, copy: &[u8]) -> Vec<mkc_platform_linux::x11::ClipboardEvent> {
        use mkc_platform_linux::x11::{ClipboardEvent, Input};
        let mut reported = Vec::new();
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            while let Some(input) = self.x.next_input().unwrap() {
                if let Input::Clipboard(event) = input {
                    for event in self.clipboard.handle(&self.x, &event) {
                        if let ClipboardEvent::PasteWanted { paste, .. } = event {
                            self.clipboard
                                .paste(&self.x, paste, Some(copy.to_vec()))
                                .unwrap();
                        } else {
                            reported.push(event);
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        reported
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_clipboard_is_offered_and_read_both_ways() {
    use mkc_platform_linux::x11::ClipboardEvent;
    let text = "text/plain;charset=utf-8".to_owned();
    let Some(server) = xvfb(display_number(2)) else {
        return;
    };
    let Platform {
        commands,
        mut events,
        ..
    } = start_on(&options(), Some(server.display.clone()))
        .await
        .unwrap();
    let mut other = OtherApp::new(&server.display);
    settle().await;

    // Another program copies: mkc hears which formats, and reads the text when a peer pastes.
    other.clipboard.offer(&other.x, vec![text.clone()]).unwrap();
    other.pump(b"").await;
    let token = match next(&mut events).await {
        Event::ClipboardChanged { token, formats } => {
            assert_eq!(formats, std::slice::from_ref(&text));
            token
        }
        event => panic!("expected a change, got {event:?}"),
    };
    commands
        .send(Command::ReadClipboard {
            read: 1,
            token,
            format: text.clone(),
            limit: 1 << 20,
        })
        .unwrap();
    other.pump("copied élsewhere".as_bytes()).await;
    assert_eq!(
        next(&mut events).await,
        Event::ClipboardRead {
            read: 1,
            data: Ok("copied élsewhere".as_bytes().to_vec()),
        }
    );

    // A peer's copy goes on the clipboard; the other program pastes a megabyte of it, which
    // travels in pieces.
    commands
        .send(Command::OfferClipboard(vec![text.clone()]))
        .unwrap();
    let reported = other.pump(b"").await;
    let Some(ClipboardEvent::Changed { token, formats }) = reported.last().cloned() else {
        panic!("the other program saw no change: {reported:?}");
    };
    assert_eq!(formats, std::slice::from_ref(&text));
    let _ = other.clipboard.read(&other.x, 7, token, &text, 4 << 20);
    other.pump(b"").await;
    let paste = match next(&mut events).await {
        Event::PasteWanted { paste, format } => {
            assert_eq!(format, text);
            paste
        }
        event => panic!("expected a paste, got {event:?}"),
    };
    let big: Vec<u8> = (0..1 << 20).map(|i: u32| b'a' + (i % 26) as u8).collect();
    commands
        .send(Command::Paste {
            paste,
            data: Some(big.clone()),
        })
        .unwrap();
    let mut got = None;
    for _ in 0..10 {
        for event in other.pump(b"").await {
            if let ClipboardEvent::Read { read: 7, data } = event {
                got = Some(data);
            }
        }
        if got.is_some() {
            break;
        }
    }
    assert_eq!(got, Some(Ok(big)), "the megabyte arrived whole");
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_monitors_move_the_edges() {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::randr::{ConnectionExt as _, MonitorInfo};
    use x11rb::protocol::xproto::ConnectionExt as _;

    let Some(server) = xvfb_sized(display_number(3), "2560x1080x24") else {
        return;
    };
    let Platform {
        commands,
        mut events,
        monitors,
        ..
    } = start_on(&options(), Some(server.display.clone()))
        .await
        .unwrap();
    assert_eq!(monitors[0].width, 2560);
    settle().await;

    // The monitor becomes 1920 wide, as when a wide monitor gives way to a smaller one.
    let (conn, screen) = x11rb::connect(Some(&server.display)).unwrap();
    let root = conn.setup().roots[screen].root;
    conn.randr_query_version(1, 5).unwrap().reply().unwrap();
    let output = conn
        .randr_get_screen_resources_current(root)
        .unwrap()
        .reply()
        .unwrap()
        .outputs[0];
    let name = conn
        .intern_atom(false, b"MKC-TEST")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.randr_set_monitor(
        root,
        MonitorInfo {
            name,
            primary: true,
            automatic: false,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            width_in_millimeters: 508,
            height_in_millimeters: 285,
            outputs: vec![output],
        },
    )
    .unwrap()
    .check()
    .unwrap();
    conn.flush().unwrap();
    let monitors = loop {
        if let Event::Monitors(monitors) = next(&mut events).await {
            break monitors;
        }
    };
    assert_eq!(
        (monitors.len(), monitors[0].width),
        (1, 1920),
        "{monitors:?}"
    );

    // Another machine's pointer entering by the right edge lands by the new one.
    commands
        .send(Command::Enter {
            edge: Edge::Right,
            fraction: 0.5,
            keys: Vec::new(),
            buttons: Vec::new(),
            locks: None,
        })
        .unwrap();
    settle().await;
    let user = X11::connect_to(Some(&server.display)).unwrap();
    let (x, _) = user.pointer().unwrap();
    assert!((1900..1920).contains(&x), "the pointer is at x {x}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grabbed_hotkey_is_reported_wherever_the_focus_is() {
    let Some(server) = xvfb(display_number(4)) else {
        return;
    };
    let Platform {
        commands,
        mut events,
        ..
    } = start_on(&options(), Some(server.display.clone()))
        .await
        .unwrap();
    let f12 = HidUsage::from_code("F12").unwrap();
    commands
        .send(Command::Hotkeys(vec![super::super::HotkeySpec {
            description: "next".into(),
            keys: vec![HidUsage::CONTROL_LEFT, f12],
        }]))
        .unwrap();
    settle().await;
    let user = X11::connect_to(Some(&server.display)).unwrap();
    // F12 alone is no hotkey.
    user.key(f12, true).unwrap();
    user.key(f12, false).unwrap();
    // Control and F12 are.
    user.key(HidUsage::CONTROL_LEFT, true).unwrap();
    user.key(f12, true).unwrap();
    user.key(f12, false).unwrap();
    user.key(HidUsage::CONTROL_LEFT, false).unwrap();
    assert_eq!(next(&mut events).await, Event::Hotkey(0));
    let again = tokio::time::timeout(Duration::from_millis(300), next(&mut events)).await;
    assert!(again.is_err(), "reported again: {again:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn copied_files_travel_as_their_paths_both_ways() {
    use mkc_platform_linux::x11::ClipboardEvent;
    let files = mkc_proto::bundle::FORMAT.to_owned();
    let Some(server) = xvfb(display_number(5)) else {
        return;
    };
    let Platform {
        commands,
        mut events,
        ..
    } = start_on(&options(), Some(server.display.clone()))
        .await
        .unwrap();
    let mut other = OtherApp::new(&server.display);
    settle().await;
    let paths = "/home/u/My Report.pdf\n/tmp/ünï";

    // A file manager copies files, as a URI list: mkc reads their paths.
    other
        .clipboard
        .offer(&other.x, vec![files.clone()])
        .unwrap();
    other.pump(b"").await;
    let token = match next(&mut events).await {
        Event::ClipboardChanged { token, formats } => {
            assert_eq!(formats, std::slice::from_ref(&files));
            token
        }
        event => panic!("expected a change, got {event:?}"),
    };
    commands
        .send(Command::ReadClipboard {
            read: 1,
            token,
            format: files.clone(),
            limit: 1 << 20,
        })
        .unwrap();
    other.pump(paths.as_bytes()).await;
    assert_eq!(
        next(&mut events).await,
        Event::ClipboardRead {
            read: 1,
            data: Ok(paths.as_bytes().to_vec()),
        }
    );

    // A peer's files, unpacked here, go on the clipboard; a file manager pastes them.
    commands
        .send(Command::OfferClipboard(vec![files.clone()]))
        .unwrap();
    let reported = other.pump(b"").await;
    let Some(ClipboardEvent::Changed { token, formats }) = reported.last().cloned() else {
        panic!("the other program saw no change: {reported:?}");
    };
    assert_eq!(formats, std::slice::from_ref(&files));
    let _ = other.clipboard.read(&other.x, 7, token, &files, 1 << 20);
    other.pump(b"").await;
    let paste = match next(&mut events).await {
        Event::PasteWanted { paste, format } => {
            assert_eq!(format, files);
            paste
        }
        event => panic!("expected a paste, got {event:?}"),
    };
    commands
        .send(Command::Paste {
            paste,
            data: Some(paths.as_bytes().to_vec()),
        })
        .unwrap();
    let mut got = None;
    for _ in 0..10 {
        for event in other.pump(b"").await {
            if let ClipboardEvent::Read { read: 7, data } = event {
                got = Some(data);
            }
        }
        if got.is_some() {
            break;
        }
    }
    assert_eq!(got, Some(Ok(paths.as_bytes().to_vec())));
}

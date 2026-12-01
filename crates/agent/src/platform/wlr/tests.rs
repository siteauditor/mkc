//! The wlroots backend against a real compositor: a headless Sway, started for each test. A second
//! connection plays the user's mouse and keyboard through virtual devices of its own. Without
//! Sway installed the tests pass without running, saying so.

use std::path::PathBuf;
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};

use mkc_core::input::InputEvent;
use mkc_core::layout::{Desktop, Edge, Rect};
use mkc_platform_linux::wlr::{Wlr, WlrEvent};
use mkc_proto::HidUsage;
use tokio::sync::mpsc::UnboundedReceiver;

use super::super::{Command, Event, Options, Platform};
use super::start_on;

/// A headless Sway, ended on drop, with the socket files it leaves when killed.
struct Sway {
    child: Child,
    socket: Option<String>,
    _dir: TempDir,
}

impl Sway {
    fn socket(&self) -> String {
        self.socket.clone().expect("Sway's socket")
    }
}

impl Drop for Sway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let (Some(socket), Some(runtime)) = (&self.socket, std::env::var_os("XDG_RUNTIME_DIR")) {
            let path = PathBuf::from(runtime).join(socket);
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(path.with_extension("lock"));
        }
    }
}

/// A scratch folder, removed on drop.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Starts a headless Sway with one 1920×1080 output, or `None` without Sway.
fn sway(test: &str) -> Option<Sway> {
    let dir = std::env::temp_dir().join(format!("mkc-sway-{}-{test}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let dir = TempDir(dir);
    let config = dir.0.join("config");
    std::fs::write(&config, "output HEADLESS-1 mode 1920x1080 position 0 0\n").ok()?;
    let log = dir.0.join("log");
    // Verbose, for the line that names the socket.
    let child = Process::new("sway")
        .arg("--verbose")
        .arg("-c")
        .arg(&config)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env("WLR_BACKENDS", "headless")
        .env("WLR_RENDERER", "pixman")
        .env("WLR_LIBINPUT_NO_DEVICES", "1")
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).ok()?)
        .spawn();
    let Ok(child) = child else {
        eprintln!("Sway is not installed: skipping the wlroots test");
        return None;
    };
    // Owned from here, so a failure below still ends it.
    let mut server = Sway {
        child,
        socket: None,
        _dir: dir,
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.socket.is_none() {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        server.socket = text
            .lines()
            .find_map(|line| line.split("wayland display '").nth(1))
            .and_then(|rest| rest.split('\'').next())
            .map(str::to_owned);
        assert!(Instant::now() < deadline, "Sway did not start:\n{text}");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The socket exists a moment before Sway takes connections with its outputs ready.
    std::thread::sleep(Duration::from_millis(300));
    Some(server)
}

fn desktop() -> Desktop {
    Desktop::new([Rect::new(0, 0, 1920, 1080)]).unwrap()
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

async fn settle() {
    tokio::time::sleep(Duration::from_millis(200)).await;
}

/// The next event a hand-driven connection reports, within two seconds.
async fn reported(wlr: &mut Wlr) -> WlrEvent {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(event) = wlr.dispatch().unwrap().into_iter().next() {
            return event;
        }
        assert!(Instant::now() < deadline, "nothing reported within 2 s");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn another_machine_places_the_pointer_and_leaves_by_the_edge() {
    let Some(server) = sway("place") else {
        return;
    };
    let Platform {
        commands,
        mut events,
        monitors,
        ..
    } = start_on(&options(), Some(server.socket())).await.unwrap();
    assert_eq!((monitors[0].width, monitors[0].height), (1920, 1080));
    // An observer with a strip along the left edge sees where the pointer really is.
    let mut observer = Wlr::connect(Some(&server.socket())).unwrap();
    observer.watch(&desktop(), &[Edge::Left]).unwrap();
    settle().await;
    observer.dispatch().unwrap();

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
            dx: 200.0,
            dy: -40.0,
        }))
        .unwrap();
    commands
        .send(Command::Inject(InputEvent::PointerMotion {
            dx: -600.0,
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
    match reported(&mut observer).await {
        WlrEvent::Reached {
            edge: Edge::Left,
            x,
            y,
        } => assert!(x < 1.0 && (498.0..=502.0).contains(&y), "at ({x}, {y})"),
        other => panic!("the pointer did not reach the left edge: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_into_a_watched_edge_is_a_crossing_and_input_is_captured() {
    let Some(server) = sway("capture") else {
        return;
    };
    let Platform {
        commands,
        mut events,
        ..
    } = start_on(&options(), Some(server.socket())).await.unwrap();
    commands.send(Command::Watch(vec![Edge::Right])).unwrap();
    settle().await;

    // The user's mouse reaches the right edge.
    let mut user = Wlr::connect(Some(&server.socket())).unwrap();
    user.place(&desktop(), (1919.0, 540.0)).unwrap();
    match next(&mut events).await {
        Event::EdgeHit {
            edge: Edge::Right,
            fraction,
            ..
        } => assert!((fraction - 0.5).abs() < 0.01, "{fraction}"),
        other => panic!("expected a crossing, got {other:?}"),
    }

    // Captured: motion, buttons and keys become events.
    commands
        .send(Command::Capture { edge: Edge::Right })
        .unwrap();
    settle().await;
    user.nudge(5.0, 3.0).unwrap();
    match next(&mut events).await {
        Event::Input(InputEvent::PointerMotion { dx, dy }) => {
            assert!(
                (dx - 5.0).abs() < 0.01 && (dy - 3.0).abs() < 0.01,
                "({dx}, {dy})"
            );
        }
        other => panic!("expected motion, got {other:?}"),
    }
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

    // Back: motion no longer reaches mkc, and the edge works again once left.
    commands
        .send(Command::Uncapture {
            edge: Edge::Right,
            fraction: 0.25,
        })
        .unwrap();
    settle().await;
    user.nudge(-20.0, 0.0).unwrap();
    settle().await;
    user.place(&desktop(), (1919.0, 800.0)).unwrap();
    match next(&mut events).await {
        Event::EdgeHit {
            edge: Edge::Right,
            fraction,
            ..
        } => assert!((fraction - 800.0 / 1080.0).abs() < 0.01, "{fraction}"),
        other => panic!("expected a second crossing, got {other:?}"),
    }
    let _ = &mut user;
}

/// Handles a hand-driven connection's events for a while, answering pastes of its copy with
/// `copy`, and returns what else it reported.
async fn pump(wlr: &mut Wlr, copy: &[u8]) -> Vec<WlrEvent> {
    let mut reported = Vec::new();
    let until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < until {
        for event in wlr.dispatch().unwrap() {
            if let WlrEvent::PasteWanted { paste, .. } = event {
                wlr.paste(paste, Some(copy.to_vec()));
            } else {
                reported.push(event);
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    reported
}

#[tokio::test(flavor = "multi_thread")]
async fn the_clipboard_is_offered_and_read_both_ways() {
    let text = "text/plain;charset=utf-8".to_owned();
    let Some(server) = sway("clipboard") else {
        return;
    };
    let Platform {
        commands,
        mut events,
        ..
    } = start_on(&options(), Some(server.socket())).await.unwrap();
    let mut other = Wlr::connect(Some(&server.socket())).unwrap();
    assert!(other.has_clipboard(), "Sway offers wlr-data-control");
    settle().await;

    // Another program copies: mkc hears which formats, and reads the text when a peer pastes.
    other.offer_clipboard(vec![text.clone()]).unwrap();
    pump(&mut other, b"").await;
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
    pump(&mut other, "copied élsewhere".as_bytes()).await;
    assert_eq!(
        next(&mut events).await,
        Event::ClipboardRead {
            read: 1,
            data: Ok("copied élsewhere".as_bytes().to_vec()),
        }
    );

    // A peer's copy goes on the clipboard, and the other program pastes a megabyte of it.
    commands
        .send(Command::OfferClipboard(vec![text.clone()]))
        .unwrap();
    let reported = pump(&mut other, b"").await;
    let Some(WlrEvent::ClipboardChanged { token, formats }) = reported
        .iter()
        .rev()
        .find(|event| matches!(event, WlrEvent::ClipboardChanged { .. }))
        .cloned()
    else {
        panic!("the other program saw no change: {reported:?}");
    };
    assert_eq!(formats, std::slice::from_ref(&text));
    other.read_clipboard(7, token, &text, 4 << 20).unwrap();
    pump(&mut other, b"").await;
    let paste = match next(&mut events).await {
        Event::PasteWanted { paste, format } => {
            assert_eq!(format, text);
            paste
        }
        event => panic!("expected a paste, got {event:?}"),
    };
    let big: Vec<u8> = (0..1u32 << 20).map(|i| b'a' + (i % 26) as u8).collect();
    commands
        .send(Command::Paste {
            paste,
            data: Some(big.clone()),
        })
        .unwrap();
    let mut got = None;
    for _ in 0..10 {
        for event in pump(&mut other, b"").await {
            if let WlrEvent::ClipboardRead { read: 7, data } = event {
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
async fn a_monitor_plugged_in_moves_the_edges() {
    let Some(server) = sway("hotplug") else {
        return;
    };
    let Platform {
        commands,
        mut events,
        monitors,
        ..
    } = start_on(&options(), Some(server.socket())).await.unwrap();
    assert_eq!(monitors.len(), 1);
    commands.send(Command::Watch(vec![Edge::Right])).unwrap();
    settle().await;

    // A second monitor, right of the first: Sway's IPC adds one, as plugging one in would.
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap();
    let suffix = format!(".{}.sock", server.child.id());
    let ipc = std::fs::read_dir(&runtime)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("sway-ipc.") && name.ends_with(&suffix))
        .map(|name| format!("{runtime}/{name}"))
        .expect("Sway's IPC socket");
    let created = Process::new("swaymsg")
        .args(["-s", &ipc, "create_output"])
        .output()
        .expect("running swaymsg");
    assert!(created.status.success(), "{created:?}");
    let monitors = loop {
        if let Event::Monitors(monitors) = next(&mut events).await {
            break monitors;
        }
    };
    assert_eq!(monitors.len(), 2, "{monitors:?}");
    // The outer right edge is now the new monitor's: the strip moved there.
    let right = monitors.iter().map(|m| m.x + m.width as i32).max().unwrap();
    assert!(right > 1920, "{monitors:?}");
    let hand = Wlr::connect(Some(&server.socket())).unwrap();
    let desktop = Desktop::new(hand.monitors()).unwrap();
    hand.place(&desktop, (f64::from(right) - 0.5, 300.0))
        .unwrap();
    hand.flush().unwrap();
    hand.nudge(5.0, 0.0).unwrap();
    hand.flush().unwrap();
    loop {
        match next(&mut events).await {
            Event::EdgeHit { edge, .. } => {
                assert_eq!(edge, Edge::Right);
                break;
            }
            Event::Monitors(_) => {}
            event => panic!("expected the new edge, got {event:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn this_machines_own_mouse_takes_control_back() {
    let Some(server) = sway("local") else {
        return;
    };
    let Platform {
        commands,
        mut events,
        ..
    } = start_on(&options(), Some(server.socket())).await.unwrap();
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
            dx: 30.0,
            dy: 0.0,
        }))
        .unwrap();
    // mkc's own injection is not this machine's input.
    let quiet = tokio::time::timeout(Duration::from_millis(700), async {
        loop {
            if next(&mut events).await == Event::LocalInput {
                return;
            }
        }
    })
    .await;
    assert!(quiet.is_err(), "mkc's own motion was taken for the user's");

    // A while later, the user moves this machine's own mouse.
    let hand = Wlr::connect(Some(&server.socket())).unwrap();
    hand.nudge(4.0, 0.0).unwrap();
    hand.flush().unwrap();
    loop {
        match next(&mut events).await {
            Event::LocalInput => break,
            Event::PointerExit { .. } | Event::Monitors(_) => {}
            event => panic!("expected this machine's own input, got {event:?}"),
        }
    }
}

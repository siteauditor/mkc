//! `mkc spike` on Windows: phase 2's hands-on experiments with low-level hooks, `SendInput` and
//! the clipboard.

use std::fmt;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mkc_core::input::InputEvent;
use mkc_core::layout::Edge;
use mkc_platform_windows::clipboard::{ClipboardListener, Notice};
use mkc_platform_windows::display::{self, ScreenRect};
use mkc_platform_windows::hook::{HookEvent, Hooks, Mode};
use mkc_platform_windows::inject::Injector;
use mkc_proto::HidUsage;

use super::EdgeArg;

#[derive(Subcommand)]
pub enum Spike {
    /// Move the pointer around a square and tap Mute twice, through SendInput
    Inject,
    /// Send every key, click, scroll and pointer move through mkc: the hooks capture and swallow
    /// it, and SendInput puts it back
    Mirror {
        /// How long the loop runs
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(5..=120))]
        seconds: u64,
    },
    /// Cross a desktop edge onto a simulated machine: the cursor parks and hides, input is
    /// captured, and moving back returns the cursor
    Edge {
        /// The desktop edge where the simulated machine sits
        #[arg(long, value_enum, default_value_t = EdgeArg::Right)]
        edge: EdgeArg,
        /// How long to wait for the crossing and the return
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(10..=300))]
        seconds: u64,
    },
    /// Read, write or watch the clipboard
    #[command(subcommand)]
    Clipboard(ClipboardAction),
}

#[derive(Subcommand)]
pub enum ClipboardAction {
    /// Print the clipboard's text
    Read,
    /// Put text on the clipboard, marked as mkc's
    Write {
        /// The text to put on the clipboard
        text: String,
    },
    /// Write a test text, then report each clipboard change, telling mkc's own from other apps'
    Watch {
        /// How long to watch
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(5..=300))]
        seconds: u64,
    },
}

pub fn run(spike: Spike) -> Result<()> {
    display::use_physical_pixels();
    match spike {
        Spike::Inject => inject(),
        Spike::Mirror { seconds } => mirror(Duration::from_secs(seconds)),
        Spike::Edge { edge, seconds } => edge_crossing(edge.into(), Duration::from_secs(seconds)),
        Spike::Clipboard(ClipboardAction::Read) => clipboard_read(),
        Spike::Clipboard(ClipboardAction::Write { text }) => clipboard_write(&text),
        Spike::Clipboard(ClipboardAction::Watch { seconds }) => {
            clipboard_watch(Duration::from_secs(seconds))
        }
    }
}

fn inject() -> Result<()> {
    let mut injector = Injector::new();
    println!("Moving the pointer around a 200-pixel square...");
    for (dx, dy) in [(10.0, 0.0), (0.0, 10.0), (-10.0, 0.0), (0.0, -10.0)] {
        for _ in 0..20 {
            injector.send(InputEvent::PointerMotion { dx, dy })?;
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    println!("Tapping Mute twice, a second apart; Windows shows its volume overlay each time...");
    for _ in 0..2 {
        for pressed in [true, false] {
            injector.send(InputEvent::Key {
                key: HidUsage::AUDIO_VOLUME_MUTE,
                pressed,
            })?;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    println!("Done.");
    Ok(())
}

fn mirror(duration: Duration) -> Result<()> {
    println!(
        "For the next {} s, every key, click, scroll and pointer move goes through mkc: the hooks \
         capture and swallow it, and SendInput puts it back. Work normally: type, use shortcuts \
         and AltGr characters, hold a key to see it repeat, click, drag and scroll. \
         Ctrl+Alt+Del always works.",
        duration.as_secs()
    );
    let mut injector = Injector::new();
    let (hooks, events) = Hooks::start(Mode::Mirror)?;
    let deadline = Instant::now() + duration;
    let mut tally = Tally::default();
    while let Some(event) = next_event(&events, deadline)? {
        match event {
            HookEvent::Input(event) => {
                tally.count(&event);
                if let Err(err) = injector.send(event) {
                    tally.failures += 1;
                    tally.last_failure = Some(format!("{err:#}"));
                }
            }
            HookEvent::UnmappedKey { vk, scan } => tally.unmapped.push((vk, scan)),
            HookEvent::FakeAltGrCtrl => tally.altgr += 1,
            HookEvent::Reinstalled(stall) => {
                println!("  hooks reinstalled after a {stall:?} stall")
            }
            HookEvent::Edge { .. } | HookEvent::LocalInput | HookEvent::Hotkey(_) => {}
        }
    }
    // Remove the hooks first, so input flows straight to Windows again, then release anything
    // the loop still holds down.
    drop(hooks);
    injector.release_all()?;
    println!("{tally}");
    Ok(())
}

/// What the loop test passed through.
#[derive(Default)]
struct Tally {
    keys: u32,
    clicks: u32,
    scrolls: u32,
    moves: u32,
    altgr: u32,
    unmapped: Vec<(u32, u32)>,
    failures: u32,
    last_failure: Option<String>,
}

impl Tally {
    fn count(&mut self, event: &InputEvent) {
        match event {
            InputEvent::Key { pressed: true, .. } => self.keys += 1,
            InputEvent::Button { pressed: true, .. } => self.clicks += 1,
            InputEvent::ScrollDiscrete { .. } | InputEvent::ScrollSmooth { .. } => {
                self.scrolls += 1;
            }
            InputEvent::PointerMotion { .. } => self.moves += 1,
            _ => {}
        }
    }
}

impl fmt::Display for Tally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Looped back {} key presses, {} clicks, {} scroll steps and {} pointer moves; dropped \
             {} fake AltGr Ctrl presses.",
            self.keys, self.clicks, self.scrolls, self.moves, self.altgr
        )?;
        if !self.unmapped.is_empty() {
            writeln!(
                f,
                "Keys with no HID usage, passed through untouched (virtual key, scan code): {:x?}",
                self.unmapped
            )?;
        }
        match &self.last_failure {
            Some(failure) => write!(
                f,
                "{} events could not be injected back; the last: {failure}",
                self.failures
            ),
            None => write!(f, "Every event was injected back."),
        }
    }
}

fn edge_crossing(edge: Edge, duration: Duration) -> Result<()> {
    let (hooks, events) = Hooks::start(Mode::Watch { edges: vec![edge] })?;
    let deadline = Instant::now() + duration;
    println!(
        "Push the pointer against the {edge:?} edge of the desktop within {} s. A simulated \
         machine sits beyond it: the cursor disappears and mkc prints what you do there. Move \
         back across the edge, or press Escape, to return.",
        duration.as_secs()
    );
    let at = loop {
        match next_event(&events, deadline)? {
            Some(HookEvent::Edge { at, .. }) => break at,
            Some(_) => {}
            None => bail!("the pointer did not touch the {edge:?} edge in time"),
        }
    };
    let monitor = display::monitors()
        .into_iter()
        .find(|monitor| monitor.contains(at))
        .context("no monitor holds the pointer")?;
    hooks.set_mode(Mode::Remote {
        park: monitor.center(),
    })?;
    println!(
        "Crossed at {at:?}: the cursor is parked and hidden, and you are on the simulated machine."
    );

    let mut remote = Simulated::enter(edge, monitor, at);
    let mut moves = 0u32;
    // Whatever happens on the simulated machine, the cursor comes back before reporting.
    let outcome = loop {
        match next_event(&events, deadline) {
            Ok(Some(HookEvent::Input(InputEvent::PointerMotion { dx, dy }))) => {
                moves += 1;
                if remote.travel(dx, dy) {
                    break Ok("the pointer came back");
                }
            }
            Ok(Some(HookEvent::Input(InputEvent::Key {
                key: HidUsage::ESCAPE,
                pressed: true,
            }))) => break Ok("Escape pressed"),
            Ok(Some(HookEvent::Input(event))) => println!("  {event:?}"),
            Ok(Some(other)) => println!("  ({other:?})"),
            Ok(None) => break Ok("time is up"),
            Err(err) => break Err(err),
        }
    };
    let back = remote.exit_point();
    hooks.set_mode(Mode::Watch { edges: Vec::new() })?;
    display::warp_cursor(back)?;
    let reason = outcome?;
    println!(
        "Returned to {back:?} ({reason}) after {moves} pointer moves on the simulated machine."
    );
    Ok(())
}

/// The next hook event before `deadline`, or `None` once it passes.
fn next_event(events: &Receiver<HookEvent>, deadline: Instant) -> Result<Option<HookEvent>> {
    let Some(left) = deadline.checked_duration_since(Instant::now()) else {
        return Ok(None);
    };
    match events.recv_timeout(left) {
        Ok(event) => Ok(Some(event)),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => bail!("the hook thread stopped"),
    }
}

/// A machine beside this one, the size of the monitor the pointer left, tracked only as a pointer
/// position.
struct Simulated {
    edge: Edge,
    monitor: ScreenRect,
    x: f64,
    y: f64,
}

impl Simulated {
    /// The pointer arrives on the simulated machine's opposite edge, at the same relative position.
    fn enter(edge: Edge, monitor: ScreenRect, at: (i32, i32)) -> Self {
        let (width, height) = (f64::from(monitor.width()), f64::from(monitor.height()));
        let (across, down) = (
            f64::from(at.0 - monitor.left),
            f64::from(at.1 - monitor.top),
        );
        let (x, y) = match edge {
            Edge::Right => (0.0, down),
            Edge::Left => (width - 1.0, down),
            Edge::Top => (across, height - 1.0),
            Edge::Bottom => (across, 0.0),
        };
        Self {
            edge,
            monitor,
            x,
            y,
        }
    }

    /// Moves the simulated pointer; true once it crosses back over the shared edge. The simulated
    /// machine's other edges stop the pointer.
    fn travel(&mut self, dx: f64, dy: f64) -> bool {
        let (width, height) = (
            f64::from(self.monitor.width()),
            f64::from(self.monitor.height()),
        );
        self.x += dx;
        self.y += dy;
        let back = match self.edge {
            Edge::Right => self.x < 0.0,
            Edge::Left => self.x > width - 1.0,
            Edge::Top => self.y > height - 1.0,
            Edge::Bottom => self.y < 0.0,
        };
        self.x = self.x.clamp(0.0, width - 1.0);
        self.y = self.y.clamp(0.0, height - 1.0);
        back
    }

    /// Where the cursor returns: just inside this machine's edge, beside where it left the
    /// simulated one.
    fn exit_point(&self) -> (i32, i32) {
        let monitor = self.monitor;
        let x = (monitor.left + self.x as i32).clamp(monitor.left, monitor.right - 1);
        let y = (monitor.top + self.y as i32).clamp(monitor.top, monitor.bottom - 1);
        match self.edge {
            Edge::Right => (monitor.right - 2, y),
            Edge::Left => (monitor.left + 1, y),
            Edge::Top => (x, monitor.top + 1),
            Edge::Bottom => (x, monitor.bottom - 2),
        }
    }
}

fn clipboard_read() -> Result<()> {
    let (clipboard, _changes) = ClipboardListener::start()?;
    match clipboard.read_text()? {
        Some(text) => println!("{text}"),
        None => println!("(the clipboard holds no text)"),
    }
    Ok(())
}

fn clipboard_write(text: &str) -> Result<()> {
    let (clipboard, _changes) = ClipboardListener::start()?;
    clipboard.write_text(text)?;
    println!(
        "Wrote {} characters; paste them anywhere.",
        text.chars().count()
    );
    Ok(())
}

fn clipboard_watch(duration: Duration) -> Result<()> {
    let (clipboard, changes) = ClipboardListener::start()?;
    let test = "mkc clipboard test";
    clipboard.write_text(test)?;
    println!(
        "Wrote {test:?} as mkc. For {} s, copy text in other apps; each change is reported, and \
         mkc's own write must show as its own.",
        duration.as_secs()
    );
    let deadline = Instant::now() + duration;
    let (mut own, mut others) = (0u32, 0u32);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let change = match changes.recv_timeout(left) {
            Ok(Notice::Change(change)) => change,
            Ok(_) => continue,
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => bail!("the clipboard thread stopped"),
        };
        if change.own {
            own += 1;
            println!("  mkc's own write: recognised, so it would not be sent back");
        } else if change.sensitive {
            others += 1;
            println!("  another app copied something it marked private: not read");
        } else if let Some(reason) = &change.unread {
            others += 1;
            println!("  another app copied something mkc could not read: {reason}");
        } else {
            others += 1;
            let text = mkc_platform_windows::clipboard::read(
                change.sequence,
                mkc_proto::message::format::TEXT,
                1 << 20,
            )
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
            println!(
                "  another app copied {}, readable as {}",
                describe(text.as_deref()),
                change.formats.join(", ")
            );
        }
    }
    println!("{own} own write(s) recognised, {others} change(s) from other apps.");
    Ok(())
}

fn describe(text: Option<&str>) -> String {
    let Some(text) = text else {
        return "something that is not text".to_owned();
    };
    let length = text.chars().count();
    let preview: String = text.chars().take(60).collect();
    let more = if length > 60 { "…" } else { "" };
    format!("{length} characters: {preview:?}{more}")
}

#[cfg(test)]
mod tests {
    use mkc_core::layout::Edge;
    use mkc_platform_windows::display::ScreenRect;

    use super::Simulated;

    const MONITOR: ScreenRect = ScreenRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };

    #[test]
    fn the_pointer_returns_beside_where_it_left_the_simulated_machine() {
        let mut remote = Simulated::enter(Edge::Right, MONITOR, (1919, 500));
        assert!(!remote.travel(300.0, 100.0));
        assert!(!remote.travel(-250.0, 0.0));
        assert!(remote.travel(-100.0, 0.0));
        assert_eq!(remote.exit_point(), (1918, 600));
    }

    #[test]
    fn the_simulated_machine_has_edges_of_its_own() {
        let mut remote = Simulated::enter(Edge::Bottom, MONITOR, (800, 1079));
        assert!(!remote.travel(0.0, 5000.0));
        assert!(!remote.travel(5000.0, 0.0));
        assert!(remote.travel(0.0, -1080.0));
        assert_eq!(remote.exit_point(), (1919, 1078));
    }
}

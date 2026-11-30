//! `mkc spike`: phase 1's hands-on experiments with the portal path GNOME and KDE use, run on a
//! real desktop by a person who can approve consent dialogs and watch the results.

use std::pin::pin;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use clap::{Subcommand, ValueEnum};
use futures_util::StreamExt;
use mkc_core::input::InputEvent;
use mkc_platform_linux::ei::{DeviceCapability, EiReceiver, EiSender, Received};
use mkc_platform_linux::portal::Edge;
use mkc_platform_linux::portal::capture::{Activation, CaptureSession, Interruption, inside_from};
use mkc_platform_linux::portal::clipboard::SessionClipboard;
use mkc_platform_linux::portal::remote_desktop::RemoteDesktopSession;
use mkc_platform_linux::{TokenStore, desktop_entry};
use mkc_proto::HidUsage;

#[derive(Subcommand)]
pub enum Spike {
    /// Move the pointer around a square and tap Mute twice, through RemoteDesktop and libei
    Inject,
    /// Capture the keyboard and mouse at a desktop edge, print what arrives, and hand them back
    Capture {
        /// The desktop edge where capture begins
        #[arg(long, value_enum, default_value_t = EdgeArg::Right)]
        edge: EdgeArg,
        /// How long mkc holds the input before handing it back
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=30))]
        seconds: u64,
        /// Push the pointer into the edge with injected motion, through the RemoteDesktop
        /// session, instead of waiting for a person to push it
        #[arg(long, conflicts_with = "with_remote_desktop")]
        self_test: bool,
        /// Keep a RemoteDesktop session and its libei sender open while a person pushes, as in
        /// the self-test but without injecting; after 30 seconds without a capture, push with
        /// injected motion to show the barrier was live
        #[arg(long)]
        with_remote_desktop: bool,
    },
    /// Read or offer clipboard text through the Clipboard portal
    #[command(subcommand)]
    Clipboard(ClipboardAction),
    /// Delete the stored restore tokens, so the next session asks for consent again
    Forget,
    /// Write the desktop entry the portals need before they accept mkc's app ID
    DesktopEntry {
        /// Delete the entry instead
        #[arg(long)]
        remove: bool,
    },
}

#[derive(Subcommand)]
pub enum ClipboardAction {
    /// Print the clipboard's text
    Read,
    /// Offer text on the clipboard for 30 seconds, or until another app copies something
    Write {
        /// The text to offer
        text: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum EdgeArg {
    Left,
    Right,
    Top,
    Bottom,
}

impl From<EdgeArg> for Edge {
    fn from(edge: EdgeArg) -> Self {
        match edge {
            EdgeArg::Left => Edge::Left,
            EdgeArg::Right => Edge::Right,
            EdgeArg::Top => Edge::Top,
            EdgeArg::Bottom => Edge::Bottom,
        }
    }
}

pub fn run(spike: Spike) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        match spike {
            Spike::Inject => inject().await,
            Spike::Capture {
                edge,
                seconds,
                self_test,
                with_remote_desktop,
            } => capture(edge.into(), seconds, self_test, with_remote_desktop).await,
            Spike::Clipboard(ClipboardAction::Read) => clipboard_read().await,
            Spike::Clipboard(ClipboardAction::Write { text }) => clipboard_write(&text).await,
            Spike::Forget => forget(),
            Spike::DesktopEntry { remove } => desktop_entry(remove),
        }
    })
}

fn desktop_entry(remove: bool) -> Result<()> {
    if remove {
        let path = desktop_entry::remove()?;
        println!("Removed {}", path.display());
    } else {
        let executable = std::env::current_exe().context("locating this executable")?;
        let path = desktop_entry::install(&executable)?;
        println!(
            "Wrote {}, launching {}",
            path.display(),
            executable.display()
        );
    }
    Ok(())
}

async fn start_remote_desktop() -> Result<RemoteDesktopSession> {
    let began = Instant::now();
    let session = RemoteDesktopSession::start()
        .await
        .context("starting a RemoteDesktop session")?;
    let how = if session.presented_token() {
        "presented the stored restore token"
    } else {
        "no stored token, so the desktop asked for consent"
    };
    println!(
        "RemoteDesktop session started in {:.1} s ({how}); clipboard {}",
        began.elapsed().as_secs_f64(),
        if session.clipboard_enabled() {
            "shared"
        } else {
            "not shared"
        }
    );
    ensure!(
        session.has_keyboard_and_pointer(),
        "the grant lacks the keyboard or the pointer"
    );
    Ok(session)
}

async fn inject() -> Result<()> {
    let session = start_remote_desktop().await?;
    let mut sender = EiSender::connect(session.connect_to_eis().await?, "mkc").await?;
    sender
        .wait_until_ready(
            &[DeviceCapability::Pointer, DeviceCapability::Keyboard],
            Duration::from_secs(5),
        )
        .await?;

    println!("Moving the pointer around a 200-pixel square...");
    for (dx, dy) in [(10.0, 0.0), (0.0, 10.0), (-10.0, 0.0), (0.0, -10.0)] {
        for _ in 0..20 {
            sender.send(InputEvent::PointerMotion { dx, dy })?;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }
    println!("Tapping Mute twice, a second apart; GNOME shows its volume overlay each time...");
    for _ in 0..2 {
        for pressed in [true, false] {
            sender.send(InputEvent::Key {
                key: HidUsage::AUDIO_VOLUME_MUTE,
                pressed,
            })?;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    sender.stop()?;
    session.close().await?;
    println!("Done. A second run should start without any dialog.");
    Ok(())
}

async fn capture(
    edge: Edge,
    seconds: u64,
    self_test: bool,
    with_remote_desktop: bool,
) -> Result<()> {
    println!("Starting an InputCapture session; GNOME 50 asks for consent every time...");
    let session = CaptureSession::start(edge)
        .await
        .context("starting an InputCapture session")?;
    println!("InputCapture v{}. Monitors:", session.version());
    for zone in session.zones() {
        println!(
            "  {}x{} at ({}, {})",
            zone.width, zone.height, zone.x, zone.y
        );
    }
    println!("Barriers on the {edge:?} edge:");
    for barrier in session.barriers() {
        println!(
            "  ({}, {}) to ({}, {})",
            barrier.x1, barrier.y1, barrier.x2, barrier.y2
        );
    }

    let mut receiver = EiReceiver::connect(session.connect_to_eis().await?, "mkc").await?;
    let mut activations = pin!(session.activations().await?);
    let mut interruptions = pin!(session.interruptions().await?);
    session.enable().await?;

    // A RemoteDesktop session with a libei sender, for the self-test to push with and for the
    // comparison run to keep open. One zero-length motion starts emulation, as a first push
    // would, without moving the pointer.
    let mut injector = if self_test || with_remote_desktop {
        let remote = start_remote_desktop().await?;
        let mut sender = EiSender::connect(remote.connect_to_eis().await?, "mkc").await?;
        sender
            .wait_until_ready(&[DeviceCapability::Pointer], Duration::from_secs(5))
            .await?;
        sender.send(InputEvent::PointerMotion { dx: 0.0, dy: 0.0 })?;
        Some((remote, sender))
    } else {
        None
    };
    // How long a person may push before injected motion takes over, if it ever does.
    let physical_window = if self_test {
        Duration::ZERO
    } else if with_remote_desktop {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(60)
    };
    if self_test {
        println!("Self-test: pushing the pointer into the {edge:?} edge with injected motion...");
    } else {
        let open = if with_remote_desktop {
            " A RemoteDesktop session is open but injects nothing yet."
        } else {
            ""
        };
        println!(
            "Push the pointer against the {edge:?} edge within {} seconds.{open} mkc then holds \
             the keyboard and mouse for {seconds} seconds, or until you press Escape, and hands \
             them back.",
            physical_window.as_secs()
        );
    }
    let (push_dx, push_dy) = match edge {
        Edge::Left => (-40.0, 0.0),
        Edge::Right => (40.0, 0.0),
        Edge::Top => (0.0, -40.0),
        Edge::Bottom => (0.0, 40.0),
    };
    // Skip, not burst, the ticks missed while waiting for a physical push: a burst would fire
    // hundreds of pushes at once, and the compositor captures the ones that land after capture
    // begins, so they would come back as captured input.
    let mut push_ticks = tokio::time::interval(Duration::from_millis(10));
    push_ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let push_after = tokio::time::sleep(physical_window);
    let mut push_after = pin!(push_after);
    let mut pushing = false;

    // Keep servicing libei while waiting: the receiver binds the keyboard and pointer when the
    // compositor announces its seat, and without bound devices there is nothing to capture into.
    let pushing_time = if injector.is_some() {
        Duration::from_secs(10)
    } else {
        Duration::ZERO
    };
    let deadline = tokio::time::sleep(physical_window + pushing_time);
    let mut deadline = pin!(deadline);
    let activation = loop {
        tokio::select! {
            () = &mut push_after, if injector.is_some() && !pushing => {
                pushing = true;
                push_ticks.reset();
                if !self_test {
                    println!(
                        "No capture from the physical push within {} seconds; now pushing with \
                         injected motion to check the barrier is live...",
                        physical_window.as_secs()
                    );
                }
            }
            _ = push_ticks.tick(), if pushing => {
                if let Some((_, sender)) = &mut injector {
                    sender.send(InputEvent::PointerMotion { dx: push_dx, dy: push_dy })?;
                }
            }
            activation = activations.next() => break activation,
            interruption = interruptions.next() => {
                session.close().await?;
                bail!("the compositor interrupted the session: {interruption:?}");
            }
            next = receiver.next() => match next? {
                Some(item) => println!("  (libei before capture: {item:?})"),
                None => {
                    session.close().await?;
                    bail!("the EIS server disconnected before any capture");
                }
            },
            () = &mut deadline => break None,
        }
    };
    if let Some((remote, mut sender)) = injector.take() {
        sender.stop()?;
        remote.close().await?;
    }
    let Some(activation) = activation else {
        session.close().await?;
        bail!("no edge crossing, physical or injected");
    };
    let trigger = if pushing {
        "injected motion"
    } else {
        "a physical push"
    };
    println!(
        "Captured at {:?}, triggered by {trigger}",
        activation.cursor
    );

    // Whatever happens while holding the input, hand it back before reporting.
    let held = hold(&mut receiver, &mut interruptions, seconds).await;
    let cursor = activation.cursor.map(|at| inside_from(edge, at));
    let released = release(&session, &activation, cursor).await;
    let _ = session.close().await;
    let (reason, summary) = held?;
    released?;
    println!("{summary}");
    println!("Released ({reason}); the pointer is back at {cursor:?}.");
    Ok(())
}

/// Prints captured input until time runs out, Escape is pressed or capture ends.
async fn hold(
    receiver: &mut EiReceiver,
    interruptions: &mut (impl futures_util::Stream<Item = Interruption> + Unpin),
    seconds: u64,
) -> Result<(&'static str, String)> {
    let deadline = tokio::time::sleep(Duration::from_secs(seconds));
    let mut deadline = pin!(deadline);
    let (mut moves, mut dx_total, mut dy_total) = (0_u32, 0.0, 0.0);
    let reason = loop {
        tokio::select! {
            () = &mut deadline => break "time is up",
            _ = interruptions.next() => break "the compositor ended capture",
            next = receiver.next() => match next? {
                None => break "the EIS server disconnected",
                Some(Received::Input(InputEvent::PointerMotion { dx, dy })) => {
                    moves += 1;
                    dx_total += dx;
                    dy_total += dy;
                }
                Some(Received::Input(event)) => {
                    println!("  {event:?}");
                    if let InputEvent::Key { key: HidUsage::ESCAPE, pressed: true } = event {
                        break "Escape pressed";
                    }
                }
                Some(Received::Ignored(what)) => println!("  (not forwarded: {what})"),
                Some(Received::Lifecycle(note)) => println!("  (libei: {note})"),
                Some(Received::Started) => println!("  (libei: capture started)"),
                Some(Received::Stopped) => println!("  (libei: capture stopped)"),
                Some(Received::Frame) => {}
            },
        }
    };
    let summary =
        format!("Pointer: {moves} motion events, {dx_total:.0} by {dy_total:.0} pixels in total.");
    Ok((reason, summary))
}

async fn release(
    session: &CaptureSession,
    activation: &Activation,
    cursor: Option<(f64, f64)>,
) -> Result<()> {
    session.release(activation, cursor).await?;
    session.disable().await
}

async fn clipboard_read() -> Result<()> {
    let session = start_remote_desktop().await?;
    let clipboard = SessionClipboard::new(&session).await?;
    let text = clipboard.read_text(1 << 20).await;
    session.close().await?;
    println!("{}", text?);
    Ok(())
}

async fn clipboard_write(text: &str) -> Result<()> {
    let session = start_remote_desktop().await?;
    let clipboard = SessionClipboard::new(&session).await?;
    println!(
        "Offering the text for 30 seconds. Paste it into any app; copying anything else ends the offer."
    );
    let pastes = clipboard
        .offer_text(text, Duration::from_secs(30), |paste| {
            match &paste.failure {
                None => println!(
                    "  served a paste as {} ({} bytes)",
                    paste.mime_type, paste.bytes
                ),
                Some(failure) => println!("  a paste as {} failed: {failure}", paste.mime_type),
            }
        })
        .await;
    session.close().await?;
    let pastes = pastes?;
    let delivered = pastes
        .iter()
        .filter(|paste| paste.failure.is_none())
        .count();
    println!(
        "The offer ended after {delivered} delivered paste(s) of {}.",
        pastes.len()
    );
    Ok(())
}

fn forget() -> Result<()> {
    for name in ["remote-desktop", "input-capture"] {
        let store = TokenStore::new(name)?;
        store.clear()?;
        println!("Deleted {}", store.path().display());
    }
    Ok(())
}

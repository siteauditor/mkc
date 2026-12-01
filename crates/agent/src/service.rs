//! `mkc service`: what mkc's Windows service runs. It keeps one mkc running as the system account
//! in the session at the console, from the sign-in screen on. It starts mkc again when a user
//! signs in or out, or another session takes the console, so the new mkc has that session's
//! tray and its user's access, and whenever mkc ends, waiting longer each time it fails quickly.

use std::path::Path;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use mkc_platform_windows::service::{self, Child, Control, Service, SessionEvent};

use crate::config::Paths;
use crate::ipc::{self, Request};
use crate::log;

/// The first wait before starting mkc again after it ended.
const FIRST_PAUSE: Duration = Duration::from_secs(2);
/// The longest wait.
const LONGEST_PAUSE: Duration = Duration::from_secs(60);
/// An mkc that ran this long before ending did not fail at the start: the waits begin again.
const STEADY: Duration = Duration::from_secs(60);
/// How long mkc has to stop when asked, before it is ended.
const STOP_PATIENCE: Duration = Duration::from_secs(5);

/// Runs as the service until Windows stops it.
pub fn run() -> Result<()> {
    let paths = Paths::system()?;
    let dir = paths
        .config
        .parent()
        .context("the service's settings have no folder")?;
    // Before anything is read or written there: the folder may have been made by someone else.
    let secured = mkc_platform_windows::security::secure_service_dir(dir)?;
    log::to_file(&paths.log.with_file_name("service.log"))?;
    log::panics();
    if let mkc_platform_windows::security::Secured::Replaced { aside, reason } = secured {
        log(format!(
            "the service's folder {reason}, so mkc set it aside as {} and starts afresh",
            aside.display()
        ));
    }
    let executable = std::env::current_exe().context("finding this executable")?;
    service::run(move |service| supervise(&service, &executable))
}

/// The mkc the service started, in its session.
struct Agent {
    session: u32,
    child: Child,
    started: Instant,
}

fn supervise(service: &Service, executable: &Path) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        log("the mkc service could not start a runtime");
        return;
    };
    service.running();
    log(format!(
        "the mkc service {} started",
        env!("CARGO_PKG_VERSION")
    ));
    let mut agent: Option<Agent> = None;
    let mut pause = FIRST_PAUSE;
    let mut start_at = Instant::now();
    loop {
        match service.controls.recv_timeout(Duration::from_secs(1)) {
            Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Control::Session(event)) => {
                if matches!(
                    event,
                    SessionEvent::Logon
                        | SessionEvent::Logoff
                        | SessionEvent::ConsoleConnect
                        | SessionEvent::ConsoleDisconnect
                ) {
                    log(format!("session change: {event:?}"));
                    stop(&runtime, &mut agent);
                    pause = FIRST_PAUSE;
                    start_at = Instant::now();
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if let Some(running) = &agent
            && running.child.wait(Duration::ZERO)
        {
            log(format!(
                "mkc in session {} ended, with code {}",
                running.session,
                running
                    .child
                    .exit_code()
                    .map_or_else(|| "unknown".to_owned(), |code| code.to_string())
            ));
            if running.started.elapsed() >= STEADY {
                pause = FIRST_PAUSE;
            }
            start_at = Instant::now() + pause;
            pause = (pause * 2).min(LONGEST_PAUSE);
            agent = None;
        }
        // Another session took the console without an event this service heard.
        if agent
            .as_ref()
            .is_some_and(|running| service::console_session() != Some(running.session))
        {
            stop(&runtime, &mut agent);
            start_at = Instant::now();
        }
        if agent.is_none()
            && Instant::now() >= start_at
            && let Some(session) = service::console_session()
        {
            match service::start_as_system(session, executable, "agent --system") {
                Ok(child) => {
                    log(format!(
                        "started mkc in session {session}, process {}",
                        child.pid
                    ));
                    agent = Some(Agent {
                        session,
                        child,
                        started: Instant::now(),
                    });
                }
                Err(err) => {
                    log(format!("could not start mkc in session {session}: {err:#}"));
                    start_at = Instant::now() + pause;
                    pause = (pause * 2).min(LONGEST_PAUSE);
                }
            }
        }
    }
    service.stopping(STOP_PATIENCE * 2);
    stop(&runtime, &mut agent);
    log("the mkc service stopped");
}

/// Stops the service's mkc, if one runs: asked first, so it releases what it holds and tells its
/// peers, then ended if it lingers.
fn stop(runtime: &tokio::runtime::Runtime, agent: &mut Option<Agent>) {
    let Some(running) = agent.take() else {
        return;
    };
    let asked = runtime.block_on(async {
        tokio::time::timeout(
            STOP_PATIENCE,
            ipc::ask_session(running.session, &Request::Stop),
        )
        .await
    });
    if !matches!(asked, Ok(Ok(Some(_)))) || !running.child.wait(STOP_PATIENCE) {
        running.child.kill();
        log(format!(
            "ended mkc in session {}, which did not stop when asked",
            running.session
        ));
    }
}

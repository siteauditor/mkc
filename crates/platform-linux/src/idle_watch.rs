//! Noticing this machine's own input on Wayland compositors that report idleness, as wlroots
//! compositors and KDE do through ext-idle-notify. GNOME has an idle monitor of its own instead.
//!
//! The compositor counts mkc's injected input as activity too, so the caller tells the two apart
//! by time: activity resumed long after mkc last injected anything is the user's.

use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};

/// Reports when input resumes after a short quiet.
pub struct IdleWatch {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    _notification: ExtIdleNotificationV1,
}

#[derive(Default)]
struct State {
    resumed: bool,
}

impl IdleWatch {
    /// Watches the compositor `display` names, a socket in `$XDG_RUNTIME_DIR`, or else
    /// `$WAYLAND_DISPLAY`'s, for input after `quiet_ms` without any. Fails where the compositor
    /// offers no idle notifications.
    pub fn connect(display: Option<&str>, quiet_ms: u32) -> Result<Self> {
        let conn = match display {
            Some(name) => {
                let runtime =
                    std::env::var_os("XDG_RUNTIME_DIR").context("$XDG_RUNTIME_DIR is not set")?;
                let socket = UnixStream::connect(PathBuf::from(runtime).join(name))
                    .with_context(|| format!("connecting to Wayland display {name}"))?;
                Connection::from_socket(socket)?
            }
            None => Connection::connect_to_env().context("connecting to the Wayland compositor")?,
        };
        let (globals, mut queue) =
            registry_queue_init::<State>(&conn).context("listing the compositor's interfaces")?;
        let qh = queue.handle();
        let notifier: ExtIdleNotifierV1 = globals
            .bind(&qh, 1..=2, ())
            .context("the compositor reports no idleness (ext-idle-notify)")?;
        let seat: WlSeat = globals.bind(&qh, 1..=8, ()).context("finding the seat")?;
        // Version 2 counts only input, not apps that keep the screen awake, such as videos.
        let notification = if notifier.version() >= 2 {
            notifier.get_input_idle_notification(quiet_ms, &seat, &qh, ())
        } else {
            notifier.get_idle_notification(quiet_ms, &seat, &qh, ())
        };
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        state.resumed = false;
        Ok(Self {
            conn,
            queue,
            state,
            _notification: notification,
        })
    }

    /// The connection's socket, to wait on.
    pub fn fd(&self) -> RawFd {
        self.conn.as_fd().as_raw_fd()
    }

    /// Whether input resumed after a quiet since the last call.
    pub fn resumed(&mut self) -> Result<bool> {
        if let Some(guard) = self.conn.prepare_read() {
            // Nothing to read is no error.
            let _ = guard.read();
        }
        self.queue.dispatch_pending(&mut self.state)?;
        self.conn.flush()?;
        Ok(std::mem::take(&mut self.state.resumed))
    }
}

impl Dispatch<ExtIdleNotificationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_idle_notification_v1::Event::Resumed = event {
            state.resumed = true;
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore ExtIdleNotifierV1);

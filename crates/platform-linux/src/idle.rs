//! GNOME's idle monitor: how long ago the last input of any kind arrived.
//!
//! No portal tells an app about input it did not capture. While another machine controls this
//! one, though, mkc knows when it last injected anything: input more recent than that came from
//! this machine's own mouse or keyboard. GNOME's compositor answers the question; other desktops
//! go without the takeover for now.

use std::time::Duration;

use anyhow::{Context, Result};

/// A connection to `org.gnome.Mutter.IdleMonitor`.
pub struct IdleMonitor {
    proxy: zbus::Proxy<'static>,
}

impl IdleMonitor {
    /// Connects to GNOME's idle monitor, and fails on desktops without one.
    pub async fn connect() -> Result<Self> {
        let bus = zbus::Connection::session()
            .await
            .context("connecting to the session bus")?;
        let proxy = zbus::Proxy::new(
            &bus,
            "org.gnome.Mutter.IdleMonitor",
            "/org/gnome/Mutter/IdleMonitor/Core",
            "org.gnome.Mutter.IdleMonitor",
        )
        .await
        .context("reaching GNOME's idle monitor")?;
        let monitor = Self { proxy };
        monitor.idle_time().await?;
        Ok(monitor)
    }

    /// The time since the last input.
    pub async fn idle_time(&self) -> Result<Duration> {
        let millis: u64 = self
            .proxy
            .call("GetIdletime", &())
            .await
            .context("asking GNOME's idle monitor")?;
        Ok(Duration::from_millis(millis))
    }
}

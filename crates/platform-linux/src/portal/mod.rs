//! The XDG desktop portals mkc uses on GNOME and KDE: RemoteDesktop to inject input,
//! InputCapture to capture it, and the Clipboard portal on the RemoteDesktop session, all filed
//! under one registered app ID.

mod barriers;
pub mod capture;
pub mod clipboard;
pub mod remote_desktop;

pub use barriers::{Edge, Rect, Segment, edge_segments};

use anyhow::{Context, Result, ensure};
use tokio::sync::OnceCell;

/// The app ID the portals file mkc's grants and restore tokens under. It names the desktop file
/// that `install --user` will write.
pub const APP_ID: &str = "io.github.siteauditor.mkc";

/// Registers mkc's app ID with the host Registry portal, once per process. The portal accepts
/// registration only before any other portal call on the connection, so every session starts
/// here, and only when mkc's desktop entry exists.
pub async fn register_app() -> Result<()> {
    static REGISTERED: OnceCell<()> = OnceCell::const_new();
    REGISTERED
        .get_or_try_init(|| async {
            ensure!(
                crate::desktop_entry::is_installed(),
                "the portal accepts the app ID {APP_ID} only once its desktop entry exists; \
                 write it with `mkc spike desktop-entry`"
            );
            let app_id = ashpd::AppID::try_from(APP_ID).context("invalid app ID")?;
            ashpd::register_host_app(app_id)
                .await
                .with_context(|| format!("registering the app ID {APP_ID} with the portal"))
        })
        .await?;
    Ok(())
}

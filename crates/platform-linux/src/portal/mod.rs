//! The XDG desktop portals mkc uses on GNOME and KDE: RemoteDesktop to inject input,
//! InputCapture to capture it, and the Clipboard portal on the RemoteDesktop session, all filed
//! under one registered app ID.

mod barriers;
pub mod capture;
pub mod clipboard;
pub mod remote_desktop;
pub mod shortcuts;

pub use barriers::{Edge, Rect, Segment, edge_segments};

use anyhow::{Context, Result, ensure};
use tokio::sync::OnceCell;

/// The app ID the portals file mkc's grants and restore tokens under. It names the desktop file
/// that `install --user` will write.
pub const APP_ID: &str = "io.github.siteauditor.mkc";

/// Whether `err` comes from the user cancelling a portal's dialog, such as GNOME's question
/// whether mkc may control this machine: a choice to respect, not a failure to retry.
pub fn refused(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ashpd::Error>(),
            Some(ashpd::Error::Response(
                ashpd::desktop::ResponseError::Cancelled
            ))
        ) || matches!(
            cause.downcast_ref::<ashpd::desktop::ResponseError>(),
            Some(ashpd::desktop::ResponseError::Cancelled)
        )
    })
}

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

#[cfg(test)]
mod tests {
    use anyhow::Context;

    #[test]
    fn a_cancelled_dialog_is_a_refusal_and_other_errors_are_not() {
        let cancelled: anyhow::Result<()> =
            Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled).into());
        let err = cancelled
            .context("starting a RemoteDesktop session")
            .unwrap_err();
        assert!(super::refused(&err));
        let other =
            anyhow::Error::from(ashpd::Error::Response(ashpd::desktop::ResponseError::Other));
        assert!(!super::refused(&other));
        assert!(!super::refused(&anyhow::anyhow!("no portal")));
    }
}

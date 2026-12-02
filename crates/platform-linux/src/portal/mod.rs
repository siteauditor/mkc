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
pub const APP_ID: &str = mkc_core::desktop::APP_ID;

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

/// Opens the D-Bus connection that ashpd keeps for every portal call of this process, on the
/// runtime this runs on, and registers mkc's app ID on it. A task on that runtime serves the
/// connection, so the runtime must last as long as the process.
pub async fn connect() -> Result<()> {
    register_app().await?;
    // In a sandbox, registering asks nothing of the portal: open the connection regardless.
    let _ = ashpd::desktop::remote_desktop::RemoteDesktop::new().await;
    Ok(())
}

/// The portal's bus name, under which it keeps each request and session as an object.
const DESKTOP: &str = "org.freedesktop.portal.Desktop";

/// Closes every request and session this process has open with the portals, which also ends
/// the dialogs they show. A start given up on leaves these behind: a consent dialog GNOME lost
/// while the screen unlocked, or one nobody answered, which the next start would otherwise
/// stack another dialog on.
pub async fn close_all() -> Result<()> {
    // All of ashpd's portals share one connection: the sender the portal files mkc's objects
    // under, and the only one it lets close them.
    let portal = ashpd::desktop::remote_desktop::RemoteDesktop::new().await?;
    let connection = portal.connection();
    let sender = connection
        .unique_name()
        .context("the session bus gave mkc no name")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    for (kind, interface) in [
        ("request", "org.freedesktop.portal.Request"),
        ("session", "org.freedesktop.portal.Session"),
    ] {
        let parent = format!("/org/freedesktop/portal/desktop/{kind}/{sender}");
        // No such object: nothing of this kind is open.
        let Ok(reply) = connection
            .call_method(
                Some(DESKTOP),
                parent.as_str(),
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
        else {
            continue;
        };
        let xml: String = reply
            .body()
            .deserialize()
            .context("reading the portal's list of mkc's objects")?;
        for child in child_nodes(&xml) {
            let path = format!("{parent}/{child}");
            // One that ended meanwhile is gone already.
            let _ = connection
                .call_method(Some(DESKTOP), path.as_str(), Some(interface), "Close", &())
                .await;
        }
    }
    Ok(())
}

/// The child nodes an introspection lists, `<node name="…"/>`, as the handle tokens they are:
/// letters, digits and underscores only.
fn child_nodes(xml: &str) -> Vec<&str> {
    xml.split("<node name=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .filter(|name| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    #[test]
    fn the_children_of_an_introspection_are_its_handle_tokens() {
        let xml = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node name="/org/freedesktop/portal/desktop/request/1_42">
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect"><arg type="s" name="xml_data" direction="out"/></method>
  </interface>
  <node name="ashpd_Xk3h9QwLr"/>
  <node name="mkc_2"/>
  <node name="../escape"/>
</node>"#;
        assert_eq!(super::child_nodes(xml), ["ashpd_Xk3h9QwLr", "mkc_2"]);
        assert!(super::child_nodes("<node/>").is_empty());
    }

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

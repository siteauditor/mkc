//! Whether this user's graphical session is the one on screen, as logind says. With fast user
//! switching, another user's session takes the screen while this one runs on in the background,
//! where mkc should neither hold the network port nor move a pointer nobody sees.

use zbus::OwnedObjectPath;

const LOGIND: &str = "org.freedesktop.login1";

/// This user's display session, as logind names it, on the system bus.
async fn display_session() -> Option<zbus::Proxy<'static>> {
    let bus = zbus::Connection::system().await.ok()?;
    let user = zbus::Proxy::new(
        &bus,
        LOGIND,
        "/org/freedesktop/login1/user/self",
        "org.freedesktop.login1.User",
    )
    .await
    .ok()?;
    let (_, path): (String, OwnedObjectPath) = user.get_property("Display").await.ok()?;
    if path.as_str() == "/" {
        return None;
    }
    zbus::Proxy::new(&bus, LOGIND, path, "org.freedesktop.login1.Session")
        .await
        .ok()
}

/// Whether this user's display session is active: `None` when logind cannot say, as without
/// systemd. A locked screen still counts as active.
pub async fn session_active() -> Option<bool> {
    display_session()
        .await?
        .get_property::<bool>("Active")
        .await
        .ok()
}

/// Whether this user's screen is locked, as the desktop tells logind; `None` when it cannot
/// say.
pub async fn screen_locked() -> Option<bool> {
    display_session()
        .await?
        .get_property::<bool>("LockedHint")
        .await
        .ok()
}

/// Asks the desktop to lock this user's screen.
pub async fn lock_screen() -> anyhow::Result<()> {
    use anyhow::Context;
    display_session()
        .await
        .context("logind knows no session of this user's to lock")?
        .call_method("Lock", &())
        .await
        .context("asking logind to lock the screen")?;
    Ok(())
}

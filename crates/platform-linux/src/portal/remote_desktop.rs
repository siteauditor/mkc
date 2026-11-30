//! RemoteDesktop: a session that lets mkc inject keyboard and pointer input through libei.
//!
//! The first start shows the desktop's consent dialog. The portal then hands back a restore
//! token, and later starts that present it skip the dialog until the user revokes the grant.

use std::os::fd::OwnedFd;

use anyhow::{Result, ensure};
use ashpd::desktop::clipboard::Clipboard;
use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::{PersistMode, Session};

use crate::TokenStore;

/// A started RemoteDesktop session.
pub struct RemoteDesktopSession {
    portal: RemoteDesktop,
    session: Session<RemoteDesktop>,
    devices: DeviceType,
    clipboard: bool,
    restored: bool,
}

impl RemoteDesktopSession {
    /// Starts a session for the keyboard and pointer, plus the clipboard when the desktop offers
    /// it, so that one grant covers everything mkc does on the receiving side.
    pub async fn start() -> Result<Self> {
        super::register_app().await?;
        let portal = RemoteDesktop::new().await?;
        ensure!(
            portal.version() >= 2,
            "the RemoteDesktop portal is version {}, and libei injection needs version 2",
            portal.version()
        );
        let tokens = TokenStore::new("remote-desktop")?;
        let token = tokens.load();
        let session = portal.create_session(Default::default()).await?;
        portal
            .select_devices(
                &session,
                SelectDevicesOptions::default()
                    .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked)
                    .set_restore_token(token.as_deref()),
            )
            .await?
            .response()?;

        // The Clipboard portal joins a session before it starts, or not at all.
        let clipboard_requested = match Clipboard::new().await {
            Ok(clipboard) => clipboard
                .request(&session, Default::default())
                .await
                .is_ok(),
            Err(_) => false,
        };

        let started = portal
            .start(&session, None, Default::default())
            .await?
            .response()?;
        // Tokens are single-use: keep the new one, or forget the old one if none came back.
        match started.restore_token() {
            Some(new_token) => tokens.save(new_token)?,
            None => tokens.clear()?,
        }
        Ok(Self {
            portal,
            session,
            devices: started.devices(),
            clipboard: clipboard_requested && started.is_clipboard_enabled(),
            restored: token.is_some(),
        })
    }

    /// Whether the user granted keyboard and pointer access.
    pub fn has_keyboard_and_pointer(&self) -> bool {
        self.devices
            .contains(DeviceType::KEYBOARD | DeviceType::POINTER)
    }

    /// Whether the session also shares the clipboard.
    pub fn clipboard_enabled(&self) -> bool {
        self.clipboard
    }

    /// Whether the start presented a stored restore token. The portal falls back to the dialog
    /// when a token is stale, so this does not prove the dialog stayed away.
    pub fn presented_token(&self) -> bool {
        self.restored
    }

    /// Opens the libei socket for injecting input.
    pub async fn connect_to_eis(&self) -> Result<OwnedFd> {
        Ok(self
            .portal
            .connect_to_eis(&self.session, Default::default())
            .await?)
    }

    pub(crate) fn session(&self) -> &Session<RemoteDesktop> {
        &self.session
    }

    /// Ends the session; the desktop stops accepting its input.
    pub async fn close(&self) -> Result<()> {
        Ok(self.session.close().await?)
    }
}

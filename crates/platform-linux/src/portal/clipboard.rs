//! The Clipboard portal on a RemoteDesktop session. Offers stay lazy in both directions: mkc
//! announces MIME types and writes data only when an app pastes, and reads only on request.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::pin::pin;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use ashpd::desktop::clipboard::{Clipboard, SetSelectionOptions};
use ashpd::desktop::remote_desktop::RemoteDesktop;
use futures_util::StreamExt;

use super::remote_desktop::RemoteDesktopSession;

/// UTF-8 text, the clipboard format every desktop understands.
pub const TEXT: &str = "text/plain;charset=utf-8";

/// The clipboard of one RemoteDesktop session.
pub struct SessionClipboard<'a> {
    portal: Clipboard,
    session: &'a RemoteDesktopSession,
}

/// One paste request served from an offer.
#[derive(Debug, Clone)]
pub struct Paste {
    pub mime_type: String,
    pub bytes: usize,
    /// Why the data did not arrive, if it did not, such as the reader closing its end first.
    pub failure: Option<String>,
}

impl<'a> SessionClipboard<'a> {
    pub async fn new(session: &'a RemoteDesktopSession) -> Result<Self> {
        ensure!(
            session.clipboard_enabled(),
            "the RemoteDesktop session was granted without the clipboard"
        );
        Ok(Self {
            portal: Clipboard::new().await?,
            session,
        })
    }

    /// Reads the current selection as UTF-8 text, refusing anything larger than `limit` bytes.
    pub async fn read_text(&self, limit: usize) -> Result<String> {
        let source: OwnedFd = self
            .portal
            .selection_read(self.session.session(), TEXT)
            .await
            .context("the selection offers no text")?
            .into();
        let bytes = tokio::task::spawn_blocking(move || read_limited(source, limit)).await??;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Makes `text` the selection and serves each paste until another app takes the selection
    /// or `duration` passes, calling `on_paste` after every paste.
    pub async fn offer_text(
        &self,
        text: &str,
        duration: Duration,
        mut on_paste: impl FnMut(&Paste),
    ) -> Result<Vec<Paste>> {
        // Listen before offering, so no request slips past.
        let transfers = self
            .portal
            .receive_selection_transfer::<RemoteDesktop>()
            .await?;
        let mut transfers = pin!(transfers);
        let owner_changes = self
            .portal
            .receive_selection_owner_changed::<RemoteDesktop>()
            .await?;
        let mut owner_changes = pin!(owner_changes);
        self.portal
            .set_selection(
                self.session.session(),
                SetSelectionOptions::default().set_mime_types(&[TEXT, "text/plain"]),
            )
            .await?;

        let mut pastes = Vec::new();
        let deadline = tokio::time::sleep(duration);
        let mut deadline = pin!(deadline);
        loop {
            tokio::select! {
                () = &mut deadline => break,
                Some((_, mime_type, serial)) = transfers.next() => {
                    // One failed paste, such as a reader that gave up, must not end the offer.
                    let written = self.write(serial, text).await;
                    self.portal
                        .selection_write_done(self.session.session(), serial, written.is_ok())
                        .await?;
                    let paste = Paste {
                        mime_type,
                        bytes: text.len(),
                        failure: written.err().map(|err| format!("{err:#}")),
                    };
                    on_paste(&paste);
                    pastes.push(paste);
                }
                Some((_, change)) = owner_changes.next() => {
                    if change.session_is_owner() == Some(false) {
                        break;
                    }
                }
                else => break,
            }
        }
        Ok(pastes)
    }

    async fn write(&self, serial: u32, text: &str) -> Result<()> {
        let sink: OwnedFd = self
            .portal
            .selection_write(self.session.session(), serial)
            .await?
            .into();
        let data = text.as_bytes().to_vec();
        tokio::task::spawn_blocking(move || -> Result<()> {
            set_blocking(&sink)?;
            let mut file = File::from(sink);
            file.write_all(&data)?;
            file.flush()?;
            Ok(())
        })
        .await?
    }
}

/// The portal's pipes arrive non-blocking, and reading or writing them on a worker thread is
/// simplest in blocking mode.
fn set_blocking(fd: &OwnedFd) -> Result<()> {
    let flags = rustix::fs::fcntl_getfl(fd)?;
    rustix::fs::fcntl_setfl(fd, flags.difference(rustix::fs::OFlags::NONBLOCK))?;
    Ok(())
}

fn read_limited(source: OwnedFd, limit: usize) -> Result<Vec<u8>> {
    set_blocking(&source)?;
    let mut bytes = Vec::new();
    let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    File::from(source).take(cap).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        bail!("the selection is larger than {limit} bytes");
    }
    Ok(bytes)
}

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
use futures_util::{Stream, StreamExt};

use super::remote_desktop::RemoteDesktopSession;

/// UTF-8 text, the clipboard format every desktop understands.
pub const TEXT: &str = "text/plain;charset=utf-8";

/// The formats mkc reads text from, best first. The X11 names appear for X11 apps under
/// XWayland.
const TEXT_FORMATS: [&str; 4] = [TEXT, "text/plain", "UTF8_STRING", "STRING"];

/// The marker KeePassXC and other password managers add to secrets; Klipper keeps such entries
/// out of its history, and mkc keeps them on this machine.
const PASSWORD_HINT: &str = "x-kde-passwordManagerHint";

/// A new owner took the selection.
#[derive(Debug, Clone)]
pub struct OwnerChange {
    /// The formats the owner offers.
    pub mime_types: Vec<String>,
    /// This session owns the selection now: mkc's own offer.
    pub ours: bool,
}

impl OwnerChange {
    /// Whether the owner marked the content as a secret.
    pub fn sensitive(&self) -> bool {
        self.mime_types
            .iter()
            .any(|mime_type| mime_type == PASSWORD_HINT)
    }

    /// Whether the owner offers `mime_type`.
    pub fn offers(&self, mime_type: &str) -> bool {
        self.mime_types.iter().any(|offered| offered == mime_type)
    }

    /// The best text format on offer, if any.
    pub fn text_format(&self) -> Option<&'static str> {
        TEXT_FORMATS
            .into_iter()
            .find(|format| self.mime_types.iter().any(|mime_type| mime_type == format))
    }
}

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
        self.read_text_as(TEXT, limit).await
    }

    /// Reads the current selection in the text format `mime_type`.
    pub async fn read_text_as(&self, mime_type: &str, limit: usize) -> Result<String> {
        let bytes = self.read(mime_type, limit).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Reads the current selection as `mime_type`, refusing anything larger than `limit` bytes.
    pub async fn read(&self, mime_type: &str, limit: usize) -> Result<Vec<u8>> {
        let source: OwnedFd = self
            .portal
            .selection_read(self.session.session(), mime_type)
            .await
            .with_context(|| format!("the selection offers no {mime_type}"))?
            .into();
        tokio::task::spawn_blocking(move || read_limited(source, limit)).await?
    }

    /// Each change of the selection's owner, including this session taking it.
    pub async fn owner_changes(&self) -> Result<impl Stream<Item = OwnerChange>> {
        Ok(self
            .portal
            .receive_selection_owner_changed::<RemoteDesktop>()
            .await?
            .map(|(_, change)| OwnerChange {
                mime_types: change.mime_types().to_vec(),
                ours: change.session_is_owner() == Some(true),
            }))
    }

    /// Each paste of this session's offer: the format asked for and the serial to answer with.
    pub async fn paste_requests(&self) -> Result<impl Stream<Item = (String, u32)>> {
        Ok(self
            .portal
            .receive_selection_transfer::<RemoteDesktop>()
            .await?
            .map(|(_, mime_type, serial)| (mime_type, serial)))
    }

    /// Takes the selection with an offer of text, to be served paste by paste.
    pub async fn offer(&self) -> Result<()> {
        self.offer_types(&[TEXT, "text/plain"]).await
    }

    /// Takes the selection with an offer of `mime_types`, to be served paste by paste.
    pub async fn offer_types(&self, mime_types: &[&str]) -> Result<()> {
        self.portal
            .set_selection(
                self.session.session(),
                SetSelectionOptions::default().set_mime_types(mime_types),
            )
            .await?;
        Ok(())
    }

    /// Answers paste request `serial` with `text`, or refuses it without text.
    pub async fn serve(&self, serial: u32, text: Option<&str>) -> Result<()> {
        self.serve_bytes(serial, text.map(str::as_bytes)).await
    }

    /// Answers paste request `serial` with `data`, or refuses it without data.
    pub async fn serve_bytes(&self, serial: u32, data: Option<&[u8]>) -> Result<()> {
        let written = match data {
            Some(data) => self.write(serial, data.to_vec()).await,
            None => Err(anyhow::anyhow!("nothing to paste")),
        };
        self.portal
            .selection_write_done(self.session.session(), serial, written.is_ok())
            .await?;
        written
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
        let mut transfers = pin!(self.paste_requests().await?);
        let mut owner_changes = pin!(self.owner_changes().await?);
        self.offer().await?;

        let mut pastes = Vec::new();
        let deadline = tokio::time::sleep(duration);
        let mut deadline = pin!(deadline);
        loop {
            tokio::select! {
                () = &mut deadline => break,
                Some((mime_type, serial)) = transfers.next() => {
                    // One failed paste, such as a reader that gave up, must not end the offer.
                    let written = self.serve(serial, Some(text)).await;
                    let paste = Paste {
                        mime_type,
                        bytes: text.len(),
                        failure: written.err().map(|err| format!("{err:#}")),
                    };
                    on_paste(&paste);
                    pastes.push(paste);
                }
                Some(change) = owner_changes.next() => {
                    if !change.ours {
                        break;
                    }
                }
                else => break,
            }
        }
        Ok(pastes)
    }

    async fn write(&self, serial: u32, data: Vec<u8>) -> Result<()> {
        let sink: OwnedFd = self
            .portal
            .selection_write(self.session.session(), serial)
            .await?
            .into();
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

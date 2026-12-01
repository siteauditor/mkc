//! Sharing the clipboard by offer and fetch. A copy sends peers only the list of formats it can
//! be read in; each peer puts that offer on its own clipboard, and fetches the data in one format
//! when an app there pastes it. So a large image moves only if it is pasted, and only once per
//! paste in the format the app wants.
//!
//! Each change on this machine gets a serial, which a fetch names: data copied after the offer
//! is never sent in its place, which matters when the later copy is a password.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use mkc_net::Fingerprint;
use mkc_proto::message::{CAP_CLIPBOARD, format};
use mkc_proto::{Message, Transfer};

use super::{Engine, PeerLink};
use crate::platform::Command;

/// How long a paste waits for the peer's data before it fails.
pub const FETCH_PATIENCE: Duration = Duration::from_secs(10);
/// A change of this machine's clipboard this soon after mkc put a peer's offer there is taken
/// for a clipboard manager copying that offer, and not offered back: two managers doing so on
/// two machines would otherwise pass one copy back and forth forever.
pub const ECHO_GUARD: Duration = Duration::from_secs(1);
/// How long a read of this machine's clipboard is waited for, before its fetch is forgotten.
const READ_PATIENCE: Duration = Duration::from_secs(30);

/// The formats mkc shares, as named on the wire.
const SHARED: [&str; 3] = [format::TEXT, format::HTML, format::PNG];

/// What the user chose about the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardSettings {
    /// Whether this machine offers its copies to peers and takes theirs.
    pub share: bool,
    /// The largest copy sent or fetched, in bytes.
    pub max_bytes: usize,
}

impl Default for ClipboardSettings {
    fn default() -> Self {
        Self {
            share: true,
            max_bytes: 32 << 20,
        }
    }
}

/// This machine's latest copy, as offered.
struct Local {
    serial: u32,
    /// The desktop's name for the change, which a read must still match.
    token: u64,
    formats: Vec<String>,
}

/// A peer's copy, which this machine's clipboard holds.
struct Remote {
    peer: Fingerprint,
    serial: u32,
    formats: Vec<String>,
    taken: Instant,
}

/// A paste waiting for a peer's data.
struct Fetch {
    peer: Fingerprint,
    paste: u64,
    format: String,
    sent: Instant,
}

/// A peer's fetch, waiting for this machine's clipboard to be read.
struct Serve {
    peer: Fingerprint,
    request: u32,
    format: String,
    started: Instant,
}

#[derive(Default)]
pub(super) struct Clipboard {
    settings: ClipboardSettings,
    serial: u32,
    local: Option<Local>,
    remote: Option<Remote>,
    next_request: u32,
    fetches: HashMap<u32, Fetch>,
    next_read: u32,
    reads: HashMap<u32, Serve>,
}

/// The formats in `formats` that mkc shares, in the order given, each once.
fn shared(formats: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for format in formats {
        if SHARED.contains(&format.as_str()) && !kept.contains(format) {
            kept.push(format.clone());
        }
    }
    kept
}

/// The formats, as the log describes them: "text and an image".
fn describe(formats: &[String]) -> String {
    let names: Vec<&str> = formats
        .iter()
        .map(|name| match name.as_str() {
            format::TEXT => "text",
            format::HTML => "formatted text",
            format::PNG => "an image",
            other => other,
        })
        .collect();
    match names.as_slice() {
        [] => "nothing".to_owned(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// A size, as the log gives it.
pub fn size(bytes: usize) -> String {
    #[expect(clippy::cast_precision_loss, reason = "a size for people to read")]
    let value = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else if bytes < 1 << 20 {
        format!("{:.1} KB", value / 1024.0)
    } else {
        format!("{:.1} MB", value / f64::from(1u32 << 20))
    }
}

impl<L: PeerLink> Engine<L> {
    /// Takes new clipboard settings while running.
    pub fn set_clipboard(&mut self, settings: ClipboardSettings) {
        if !settings.share {
            // Nothing copied here is offered any more.
            self.clip.local = None;
        }
        self.clip.settings = settings;
    }

    /// Another app changed this machine's clipboard: offer it to the peers.
    pub(super) fn clipboard_changed(&mut self, token: u64, formats: &[String], now: Instant) {
        let echo = self
            .clip
            .remote
            .take()
            .is_some_and(|remote| now.duration_since(remote.taken) < ECHO_GUARD);
        self.clip.local = None;
        if echo {
            self.note("a clipboard manager copied the clipboard mkc had just filled; that copy stays here".into());
            return;
        }
        let formats = shared(formats);
        if !self.clip.settings.share || formats.is_empty() {
            return;
        }
        self.clip.serial = self.clip.serial.wrapping_add(1);
        let serial = self.clip.serial;
        let mut offered = Vec::new();
        for (peer, link) in &self.links {
            if link.hello().supports(CAP_CLIPBOARD, 0)
                && link.send(Message::ClipboardOffer {
                    serial,
                    formats: formats.clone(),
                })
            {
                offered.push(self.name_or_key(peer));
            }
        }
        if !offered.is_empty() {
            self.note(format!(
                "offered {} copied here to {}",
                describe(&formats),
                offered.join(", ")
            ));
        }
        self.clip.local = Some(Local {
            serial,
            token,
            formats,
        });
    }

    /// A peer copied something: this machine's clipboard offers it, to be fetched on paste.
    pub(super) fn offer_received(
        &mut self,
        peer: Fingerprint,
        serial: u32,
        formats: &[String],
        now: Instant,
    ) {
        let formats = shared(formats);
        if !self.clip.settings.share || formats.is_empty() {
            return;
        }
        let name = self.name_or_key(&peer);
        self.note(format!(
            "{name} copied {}; pasting it here fetches it",
            describe(&formats)
        ));
        self.command(Command::OfferClipboard(formats.clone()));
        self.clip.local = None;
        self.clip.remote = Some(Remote {
            peer,
            serial,
            formats,
            taken: now,
        });
    }

    /// An app pastes the peer's offer here in `format`: fetch it.
    pub(super) fn paste_wanted(&mut self, paste: u64, format: String, now: Instant) {
        let Some(remote) = self
            .clip
            .remote
            .as_ref()
            .filter(|remote| remote.formats.contains(&format))
        else {
            self.command(Command::Paste { paste, data: None });
            return;
        };
        let (peer, serial) = (remote.peer, remote.serial);
        let Some(link) = self.links.get(&peer) else {
            let name = self.name_or_key(&peer);
            self.note(format!(
                "{name} is not connected, so what it copied cannot be pasted"
            ));
            self.command(Command::Paste { paste, data: None });
            return;
        };
        self.clip.next_request = self.clip.next_request.wrapping_add(1);
        let request = self.clip.next_request;
        link.send(Message::ClipboardFetch {
            request,
            serial,
            format: format.clone(),
            max: self.clip.settings.max_bytes as u64,
        });
        self.clip.fetches.insert(
            request,
            Fetch {
                peer,
                paste,
                format,
                sent: now,
            },
        );
    }

    /// A peer pastes this machine's offer: read the clipboard for it, unless it changed since.
    pub(super) fn fetch_received(
        &mut self,
        peer: Fingerprint,
        request: u32,
        serial: u32,
        format: String,
        max: u64,
        now: Instant,
    ) {
        let reason = match &self.clip.local {
            _ if !self.clip.settings.share => Some("this machine no longer shares its clipboard"),
            Some(local) if local.serial == serial && local.formats.contains(&format) => None,
            Some(local) if local.serial == serial => Some("the copy has no such format"),
            _ => Some("the clipboard changed since that copy"),
        };
        if let Some(reason) = reason {
            if let Some(link) = self.links.get(&peer) {
                link.send(Message::ClipboardRefused {
                    request,
                    reason: reason.to_owned(),
                });
            }
            return;
        }
        let Some(local) = &self.clip.local else {
            return;
        };
        let limit = self
            .clip
            .settings
            .max_bytes
            .min(usize::try_from(max).unwrap_or(usize::MAX));
        self.clip.next_read = self.clip.next_read.wrapping_add(1);
        let read = self.clip.next_read;
        self.command(Command::ReadClipboard {
            read,
            token: local.token,
            format: format.clone(),
            limit,
        });
        self.clip.reads.insert(
            read,
            Serve {
                peer,
                request,
                format,
                started: now,
            },
        );
    }

    /// The desktop read this machine's clipboard for a peer's fetch.
    pub(super) fn clipboard_read(
        &mut self,
        read: u32,
        data: Result<Vec<u8>, String>,
        now: Instant,
    ) {
        let Some(serve) = self.clip.reads.remove(&read) else {
            return;
        };
        let name = self.name_or_key(&serve.peer);
        let Some(link) = self.links.get(&serve.peer) else {
            return;
        };
        match data {
            Ok(data) => {
                let note = format!(
                    "sent {name} {} of {} in {} ms",
                    size(data.len()),
                    serve.format,
                    now.duration_since(serve.started).as_millis()
                );
                link.send_transfer(Transfer::ClipboardData {
                    request: serve.request,
                    data,
                });
                self.note(note);
            }
            Err(reason) => {
                link.send(Message::ClipboardRefused {
                    request: serve.request,
                    reason: reason.clone(),
                });
                self.note(format!("could not send {name} the clipboard: {reason}"));
            }
        }
    }

    /// A peer's answer to a fetch: its data, or `Err` with why it refused.
    pub(super) fn fetch_answered(
        &mut self,
        peer: Fingerprint,
        request: u32,
        data: Result<Vec<u8>, String>,
        now: Instant,
    ) {
        if self
            .clip
            .fetches
            .get(&request)
            .is_none_or(|fetch| fetch.peer != peer)
        {
            return;
        }
        let Some(fetch) = self.clip.fetches.remove(&request) else {
            return;
        };
        let name = self.name_or_key(&peer);
        match data {
            Ok(data) => {
                self.note(format!(
                    "pasted {} of {} from {name} in {} ms",
                    size(data.len()),
                    fetch.format,
                    now.duration_since(fetch.sent).as_millis()
                ));
                self.command(Command::Paste {
                    paste: fetch.paste,
                    data: Some(data),
                });
            }
            Err(reason) => {
                self.note(format!("{name} could not send what it copied: {reason}"));
                self.command(Command::Paste {
                    paste: fetch.paste,
                    data: None,
                });
            }
        }
    }

    /// Fails the pastes that waited too long, and forgets reads that never finished.
    pub(super) fn clipboard_tick(&mut self, now: Instant) {
        let late: Vec<u32> = self
            .clip
            .fetches
            .iter()
            .filter(|(_, fetch)| now.duration_since(fetch.sent) > FETCH_PATIENCE)
            .map(|(request, _)| *request)
            .collect();
        for request in late {
            if let Some(fetch) = self.clip.fetches.remove(&request) {
                let name = self.name_or_key(&fetch.peer);
                self.note(format!(
                    "{name} did not send what it copied within {} s",
                    FETCH_PATIENCE.as_secs()
                ));
                self.command(Command::Paste {
                    paste: fetch.paste,
                    data: None,
                });
            }
        }
        self.clip
            .reads
            .retain(|_, serve| now.duration_since(serve.started) <= READ_PATIENCE);
    }

    /// Fails the pastes waiting on `peer`, or on every peer when it is `None`.
    pub(super) fn fail_fetches(&mut self, peer: Option<Fingerprint>) {
        let failed: Vec<u32> = self
            .clip
            .fetches
            .iter()
            .filter(|(_, fetch)| peer.is_none_or(|peer| fetch.peer == peer))
            .map(|(request, _)| *request)
            .collect();
        for request in failed {
            if let Some(fetch) = self.clip.fetches.remove(&request) {
                self.command(Command::Paste {
                    paste: fetch.paste,
                    data: None,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{describe, shared, size};

    #[test]
    fn only_known_formats_are_shared_each_once() {
        let offered: Vec<String> = ["image/png", "x-special", "text/html", "image/png"]
            .map(String::from)
            .to_vec();
        assert_eq!(shared(&offered), ["image/png", "text/html"]);
    }

    #[test]
    fn formats_and_sizes_read_well_in_the_log() {
        let formats: Vec<String> = ["text/plain;charset=utf-8", "text/html", "image/png"]
            .map(String::from)
            .to_vec();
        assert_eq!(describe(&formats), "text, formatted text and an image");
        assert_eq!(describe(&formats[..1]), "text");
        assert_eq!(size(512), "512 bytes");
        assert_eq!(size(1536), "1.5 KB");
        assert_eq!(size(3 << 20), "3.0 MB");
    }
}

//! The clipboard on wlroots compositors, through wlr-data-control, which lets a client with no
//! window follow and set the selection, as clipboard managers do.
//!
//! Offers stay lazy both ways, as on the other desktops: a peer's copy goes on the clipboard as
//! a list of MIME types, served when pasted; another client's copy is read only when a peer
//! pastes it. mkc marks its own offers with a private type, to tell them from others' copies.
//! Pipes are read and written on threads of their own, so a slow client never holds up input.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};

use anyhow::{Context, Result};
use mkc_core::clipboard::{decode_text, uris};
use mkc_proto::message::format;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use super::{State, WlrEvent};

/// The start of the private type that marks an offer as this connection's own; the process and
/// a count complete it, so two connections tell each other's offers apart.
const MARKER: &str = "application/x-mkc-owner";
/// The marker KeePassXC and other password managers add to secrets.
const PASSWORD_HINT: &str = "x-kde-passwordManagerHint";
/// The text types mkc reads, best first, and offers.
/// Copied files, on the wire.
const FILES: &str = mkc_proto::bundle::FORMAT;
const TEXT_TYPES: [&str; 5] = [format::TEXT, "text/plain", "UTF8_STRING", "STRING", "TEXT"];

/// The MIME types an offer lists, gathered as they arrive.
#[derive(Default)]
pub struct OfferTypes(Mutex<Vec<String>>);

impl OfferTypes {
    fn list(&self) -> Vec<String> {
        self.0.lock().map(|types| types.clone()).unwrap_or_default()
    }
}

/// The clipboard's part of the compositor state.
pub struct Clipboard {
    /// The private type that marks this connection's offers.
    marker: String,
    manager: ZwlrDataControlManagerV1,
    device: ZwlrDataControlDeviceV1,
    /// Another client's copy, and the types it lists.
    current: Option<(ZwlrDataControlOfferV1, Vec<String>)>,
    /// The compositor's first selection event, which describes the clipboard as it was, not a
    /// change: the other desktops report only changes.
    seen_first: bool,
    token: u64,
    /// mkc's own offer, while it holds the clipboard.
    source: Option<ZwlrDataControlSourceV1>,
    offered: Vec<String>,
    next_paste: u64,
    /// Pipes of pastes waiting for a peer's data, with the MIME type asked for.
    waiting: HashMap<u64, (OwnedFd, String)>,
    /// Reads finished on their threads.
    finished: (Sender<WlrEvent>, Receiver<WlrEvent>),
}

impl Clipboard {
    pub fn new(manager: ZwlrDataControlManagerV1, seat: &WlSeat, qh: &QueueHandle<State>) -> Self {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let device = manager.get_data_device(seat, qh, ());
        Self {
            marker: format!("{MARKER}-{}-{count}", std::process::id()),
            manager,
            device,
            current: None,
            seen_first: false,
            token: 0,
            source: None,
            offered: Vec::new(),
            next_paste: 0,
            waiting: HashMap::new(),
            finished: channel(),
        }
    }

    /// Reads finished since the last call.
    pub fn finished(&self) -> Vec<WlrEvent> {
        self.finished.1.try_iter().collect()
    }

    /// Puts a peer's copy in `formats` on the clipboard, served when pasted.
    pub fn offer(&mut self, qh: &QueueHandle<State>, formats: Vec<String>) {
        let source = self.manager.create_data_source(qh, ());
        for wire in &formats {
            for mime in mime_types(wire) {
                source.offer((*mime).to_owned());
            }
        }
        source.offer(self.marker.clone());
        self.device.set_selection(Some(&source));
        if let Some(old) = self.source.replace(source) {
            old.destroy();
        }
        self.offered = formats;
    }

    /// Reads another client's copy in the wire `format`, if it is still change `token`.
    pub fn read(&self, read: u32, token: u64, wire: &str, limit: usize) {
        let fail = |reason: &str| {
            let _ = self.finished.0.send(WlrEvent::ClipboardRead {
                read,
                data: Err(reason.to_owned()),
            });
        };
        let Some((offer, types)) = self.current.as_ref().filter(|_| token == self.token) else {
            return fail("the clipboard changed since that copy");
        };
        let Some(mime) = source_type(wire, types) else {
            return fail("the copy has no such format");
        };
        let (reader, writer) = match rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) {
            Ok(pipe) => pipe,
            Err(err) => return fail(&format!("making a pipe: {err}")),
        };
        offer.receive(mime.clone(), writer.as_fd());
        // The compositor holds its own copy of the writing end, which the copying client gets.
        drop(writer);
        let done = self.finished.0.clone();
        let wire = wire.to_owned();
        std::thread::spawn(move || {
            let data = read_limited(reader, limit).map(|bytes| match wire.as_str() {
                format::TEXT | format::HTML => decode_text(&bytes).into_bytes(),
                FILES => uris::paths_text(&bytes),
                _ => bytes,
            });
            let _ = done.send(WlrEvent::ClipboardRead {
                read,
                data: data.map_err(|err| format!("{err:#}")),
            });
        });
    }

    /// Answers paste `paste` with the peer's data, or fails it with none.
    pub fn paste(&mut self, paste: u64, data: Option<Vec<u8>>) {
        let Some((pipe, mime)) = self.waiting.remove(&paste) else {
            return;
        };
        std::thread::spawn(move || {
            if let Some(mut data) = data {
                if uris::TYPES.contains(&mime.as_str()) {
                    data = uris::from_paths_text(&mime, &data);
                }
                let _ = File::from(pipe).write_all(&data);
            }
        });
    }
}

/// The MIME types a wire format is offered as.
fn mime_types(wire: &str) -> &'static [&'static str] {
    match wire {
        format::TEXT => &TEXT_TYPES,
        format::HTML => &["text/html"],
        format::PNG => &["image/png"],
        FILES => &uris::TYPES,
        _ => &[],
    }
}

/// The wire formats, as their names are kept.
const WIRE: [&str; 4] = [format::TEXT, format::HTML, format::PNG, FILES];

/// The wire format a pasted MIME type is served from.
fn wire_of(mime: &str) -> Option<&'static str> {
    WIRE.into_iter()
        .find(|wire| mime_types(wire).contains(&mime))
}

/// The best of `types` to read the wire format from.
fn source_type(wire: &str, types: &[String]) -> Option<String> {
    mime_types(wire)
        .iter()
        .find(|mime| types.iter().any(|offered| offered == *mime))
        .map(|mime| (*mime).to_owned())
}

/// The wire formats a copy listing `types` can be read in; none for a secret.
fn formats(types: &[String]) -> Vec<String> {
    if types.iter().any(|mime| mime == PASSWORD_HINT) {
        return Vec::new();
    }
    WIRE.into_iter()
        .filter(|wire| source_type(wire, types).is_some())
        .map(String::from)
        .collect()
}

fn read_limited(pipe: OwnedFd, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    File::from(pipe)
        .take(cap)
        .read_to_end(&mut bytes)
        .context("reading the copy")?;
    anyhow::ensure!(
        bytes.len() <= limit,
        "the copy is larger than the {} MB limit",
        limit >> 20
    );
    Ok(bytes)
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(clipboard) = state.clipboard.as_mut() else {
            return;
        };
        match event {
            zwlr_data_control_device_v1::Event::Selection { id } => {
                if let Some((old, _)) = clipboard.current.take() {
                    old.destroy();
                }
                let types = id
                    .as_ref()
                    .and_then(|offer| offer.data::<OfferTypes>().map(OfferTypes::list))
                    .unwrap_or_default();
                if types.contains(&clipboard.marker) {
                    // mkc's own offer, back from the compositor.
                    if let Some(offer) = id {
                        offer.destroy();
                    }
                    return;
                }
                clipboard.offered.clear();
                clipboard.token += 1;
                let formats = formats(&types);
                if let Some(offer) = id {
                    clipboard.current = Some((offer, types));
                }
                if std::mem::replace(&mut clipboard.seen_first, true) {
                    state.pending.push(WlrEvent::ClipboardChanged {
                        token: clipboard.token,
                        formats,
                    });
                }
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                offer.destroy();
            }
            _ => {}
        }
    }

    event_created_child!(State, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, OfferTypes::default()),
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, OfferTypes> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        types: &OfferTypes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Ok(mut list) = types.0.lock()
        {
            list.push(mime_type);
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        source: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(clipboard) = state.clipboard.as_mut() else {
            return;
        };
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                // The marker is never meant to be pasted; anything else waits for the peer.
                let Some(wire) = wire_of(&mime_type)
                    .filter(|wire| clipboard.offered.iter().any(|offered| offered == wire))
                else {
                    return;
                };
                clipboard.next_paste += 1;
                clipboard
                    .waiting
                    .insert(clipboard.next_paste, (fd, mime_type));
                state.pending.push(WlrEvent::PasteWanted {
                    paste: clipboard.next_paste,
                    format: wire.to_owned(),
                });
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                if clipboard.source.as_ref() == Some(source) {
                    clipboard.source = None;
                    clipboard.offered.clear();
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrDataControlManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlManagerV1,
        _: <ZwlrDataControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::{formats, source_type, wire_of};

    fn types(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn copies_read_as_wire_formats_and_secrets_stay() {
        let copy = types(&["text/html", "UTF8_STRING", "image/png", "x-special"]);
        assert_eq!(
            formats(&copy),
            ["text/plain;charset=utf-8", "text/html", "image/png"]
        );
        assert_eq!(
            source_type("text/plain;charset=utf-8", &copy).as_deref(),
            Some("UTF8_STRING")
        );
        let secret = types(&["text/plain", "x-kde-passwordManagerHint"]);
        assert!(formats(&secret).is_empty());
        assert_eq!(wire_of("STRING"), Some("text/plain;charset=utf-8"));
        assert_eq!(wire_of("application/x-mkc-owner-1-0"), None);
        // Copied files, as file managers list them.
        let files = types(&[
            "x-special/gnome-copied-files",
            "text/uri-list",
            "text/plain",
        ]);
        assert!(formats(&files).iter().any(|wire| wire == super::FILES));
        assert_eq!(
            source_type(super::FILES, &files).as_deref(),
            Some("text/uri-list")
        );
        assert_eq!(wire_of("x-special/gnome-copied-files"), Some(super::FILES));
    }
}

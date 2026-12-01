//! The X11 clipboard: the CLIPBOARD selection, which one client owns at a time and hands to others
//! on request.
//!
//! - **Changes** arrive through XFixes. For another client's, mkc asks which TARGETS it offers,
//!   and reports them as wire formats.
//! - **Reads** for a peer convert the selection into a property of mkc's window, one at a time,
//!   in pieces (INCR) when the copy is large.
//! - **Offers** of a peer's copy make mkc's window the owner. Each request another client makes
//!   waits for the peer's data, which is then written into the requestor's property, in pieces
//!   when large.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use mkc_core::clipboard::{decode_text, uris};
use mkc_proto::message::format;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{self, ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux,
    EventMask, PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, Window,
    WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

use super::X11;

/// A read of another client's copy gives up after this long without an answer.
const READ_PATIENCE: Duration = Duration::from_secs(5);
/// Data larger than this goes to a requestor in pieces, which every client understands.
const PIECE: usize = 256 * 1024;
/// A transfer in pieces that the requestor stops taking is dropped after this long.
const SEND_PATIENCE: Duration = Duration::from_secs(30);
/// The marker KeePassXC and other password managers add to secrets.
const PASSWORD_HINT: &str = "x-kde-passwordManagerHint";

/// What the clipboard reports.
#[derive(Debug, Clone, PartialEq)]
pub enum ClipboardEvent {
    /// Another client took the clipboard; it can be read in `formats`, none if it holds nothing
    /// mkc shares or something marked secret.
    Changed { token: u64, formats: Vec<String> },
    /// A read finished.
    Read {
        read: u32,
        data: std::result::Result<Vec<u8>, String>,
    },
    /// A client pastes mkc's offer in the wire `format`.
    PasteWanted { paste: u64, format: String },
    /// Something went wrong that the user should hear about.
    Problem(String),
}

struct Atoms {
    clipboard: Atom,
    targets: Atom,
    timestamp: Atom,
    incr: Atom,
    /// Where mkc receives what it converts.
    property: Atom,
    /// Where mkc receives the TARGETS list.
    targets_property: Atom,
    /// Each wire format's X targets, best first.
    text: Vec<Atom>,
    html: Atom,
    png: Atom,
    /// Copied files: `text/uri-list` and GNOME's.
    files: Vec<Atom>,
    password_hint: Atom,
}

/// Copied files, on the wire.
const FILES: &str = mkc_proto::bundle::FORMAT;
/// The wire formats, as their names are kept.
const WIRE: [&str; 4] = [format::TEXT, format::HTML, format::PNG, FILES];

/// A read a peer asked for.
struct Read {
    read: u32,
    target: Atom,
    format: &'static str,
    limit: usize,
}

/// The read whose conversion is under way.
struct InFlight {
    read: Read,
    started: Instant,
    /// Data so far, once the owner sends it in pieces.
    pieces: Option<Vec<u8>>,
}

/// A client's request for mkc's offer, waiting for the peer's data.
#[derive(Clone, Copy)]
struct Request {
    requestor: Window,
    target: Atom,
    property: Atom,
    time: u32,
}

/// Data going to a requestor in pieces.
struct Outgoing {
    request: Request,
    data: Vec<u8>,
    sent: usize,
    last: Instant,
}

pub struct Clipboard {
    window: Window,
    atoms: Atoms,
    token: u64,
    /// The targets another client's copy offers, once it has said.
    targets: Vec<Atom>,
    /// The change whose targets mkc asked for.
    asking: Option<u64>,
    /// The wire formats of the peer's copy mkc owns the clipboard with.
    offered: Vec<String>,
    queued: VecDeque<Read>,
    in_flight: Option<InFlight>,
    next_paste: u64,
    waiting: HashMap<u64, Request>,
    sending: HashMap<(Window, Atom), Outgoing>,
}

impl Clipboard {
    /// Starts following the clipboard.
    pub fn new(x: &X11) -> Result<Self> {
        let conn = &x.conn;
        conn.xfixes_query_version(5, 0)?
            .reply()
            .context("asking for XFixes")?;
        let window = conn.generate_id()?;
        conn.create_window(
            0,
            window,
            x.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        let intern = |name: &str| -> Result<Atom> {
            Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };
        let atoms = Atoms {
            clipboard: intern("CLIPBOARD")?,
            targets: intern("TARGETS")?,
            timestamp: intern("TIMESTAMP")?,
            incr: intern("INCR")?,
            property: intern("MKC_SELECTION")?,
            targets_property: intern("MKC_TARGETS")?,
            text: vec![
                intern("UTF8_STRING")?,
                intern("text/plain;charset=utf-8")?,
                intern("text/plain")?,
                AtomEnum::STRING.into(),
            ],
            html: intern("text/html")?,
            png: intern("image/png")?,
            files: uris::TYPES
                .iter()
                .map(|name| intern(name))
                .collect::<Result<_>>()?,
            password_hint: intern(PASSWORD_HINT)?,
        };
        conn.xfixes_select_selection_input(
            window,
            atoms.clipboard,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )?;
        conn.flush()?;
        Ok(Self {
            window,
            atoms,
            token: 0,
            targets: Vec::new(),
            asking: None,
            offered: Vec::new(),
            queued: VecDeque::new(),
            in_flight: None,
            next_paste: 0,
            waiting: HashMap::new(),
            sending: HashMap::new(),
        })
    }

    /// Whether `event` is the clipboard's to handle.
    pub fn wants(event: &Event) -> bool {
        matches!(
            event,
            Event::XfixesSelectionNotify(_)
                | Event::SelectionNotify(_)
                | Event::SelectionRequest(_)
                | Event::SelectionClear(_)
                | Event::PropertyNotify(_)
        )
    }

    /// Handles an event [`wants`](Self::wants) took, and says what came of it.
    pub fn handle(&mut self, x: &X11, event: &Event) -> Vec<ClipboardEvent> {
        let mut out = Vec::new();
        let handled = match event {
            Event::XfixesSelectionNotify(change) => self.changed(x, change, &mut out),
            Event::SelectionNotify(notify) => self.converted(x, notify, &mut out),
            Event::SelectionRequest(request) => self.requested(x, request, &mut out),
            Event::SelectionClear(clear) => {
                if clear.selection == self.atoms.clipboard {
                    self.offered.clear();
                }
                Ok(())
            }
            Event::PropertyNotify(property) => self.property(x, property, &mut out),
            _ => Ok(()),
        };
        if let Err(err) = handled.and_then(|()| Ok(x.conn.flush()?)) {
            out.push(ClipboardEvent::Problem(format!("the X clipboard: {err:#}")));
        }
        out
    }

    /// Owns the clipboard with a peer's copy in `formats`, to be served when pasted.
    pub fn offer(&mut self, x: &X11, formats: Vec<String>) -> Result<()> {
        x.conn
            .set_selection_owner(self.window, self.atoms.clipboard, x11rb::CURRENT_TIME)?;
        let owner = x
            .conn
            .get_selection_owner(self.atoms.clipboard)?
            .reply()?
            .owner;
        if owner != self.window {
            bail!("another client kept the clipboard");
        }
        self.offered = formats;
        Ok(())
    }

    /// Reads the clipboard in the wire `format` for a peer, if it still holds change `token`.
    pub fn read(
        &mut self,
        x: &X11,
        read: u32,
        token: u64,
        format: &str,
        limit: usize,
    ) -> Vec<ClipboardEvent> {
        let fail = |reason: &str| {
            vec![ClipboardEvent::Read {
                read,
                data: Err(reason.to_owned()),
            }]
        };
        if token != self.token {
            return fail("the clipboard changed since that copy");
        }
        let Some((target, format)) = self.source(format) else {
            return fail("the copy has no such format");
        };
        self.queued.push_back(Read {
            read,
            target,
            format,
            limit,
        });
        let mut out = Vec::new();
        if let Err(err) = self.next_read(x).and_then(|()| Ok(x.conn.flush()?)) {
            out.push(ClipboardEvent::Problem(format!("the X clipboard: {err:#}")));
        }
        out
    }

    /// Answers paste `paste` with the peer's data in its wire format, or refuses it.
    pub fn paste(&mut self, x: &X11, paste: u64, data: Option<Vec<u8>>) -> Result<()> {
        let Some(request) = self.waiting.remove(&paste) else {
            return Ok(());
        };
        match data {
            Some(data) => self.reply(x, request, self.convert_out(request.target, data))?,
            None => self.notify(x, request, x11rb::NONE)?,
        }
        x.conn.flush()?;
        Ok(())
    }

    /// Gives up on reads and transfers that stalled.
    pub fn tick(&mut self, x: &X11) -> Vec<ClipboardEvent> {
        let mut out = Vec::new();
        if self
            .in_flight
            .as_ref()
            .is_some_and(|flight| flight.started.elapsed() > READ_PATIENCE)
            && let Some(flight) = self.in_flight.take()
        {
            out.push(ClipboardEvent::Read {
                read: flight.read.read,
                data: Err("the program that copied did not answer".into()),
            });
            if let Err(err) = self.next_read(x) {
                out.push(ClipboardEvent::Problem(format!("the X clipboard: {err:#}")));
            }
        }
        self.sending
            .retain(|_, outgoing| outgoing.last.elapsed() < SEND_PATIENCE);
        out
    }

    /// The X target to read the wire `format` from, among the current copy's targets.
    fn source(&self, wire: &str) -> Option<(Atom, &'static str)> {
        let candidates: &[Atom] = match wire {
            format::TEXT => &self.atoms.text,
            format::HTML => std::slice::from_ref(&self.atoms.html),
            format::PNG => std::slice::from_ref(&self.atoms.png),
            FILES => &self.atoms.files,
            _ => return None,
        };
        let wire = WIRE.into_iter().find(|known| *known == wire)?;
        candidates
            .iter()
            .find(|target| self.targets.contains(target))
            .map(|target| (*target, wire))
    }

    /// The wire format a request for `target` is served from, if mkc offered it.
    fn wire_of(&self, target: Atom) -> Option<&'static str> {
        let wire = if self.atoms.text.contains(&target) {
            format::TEXT
        } else if target == self.atoms.html {
            format::HTML
        } else if target == self.atoms.png {
            format::PNG
        } else if self.atoms.files.contains(&target) {
            FILES
        } else {
            return None;
        };
        self.offered
            .iter()
            .any(|offered| offered == wire)
            .then_some(wire)
    }

    fn changed(
        &mut self,
        x: &X11,
        change: &xfixes::SelectionNotifyEvent,
        out: &mut Vec<ClipboardEvent>,
    ) -> Result<()> {
        if change.selection != self.atoms.clipboard || change.owner == self.window {
            return Ok(());
        }
        self.offered.clear();
        self.token += 1;
        self.targets.clear();
        if change.owner == x11rb::NONE {
            out.push(ClipboardEvent::Changed {
                token: self.token,
                formats: Vec::new(),
            });
            return Ok(());
        }
        self.asking = Some(self.token);
        x.conn.convert_selection(
            self.window,
            self.atoms.clipboard,
            self.atoms.targets,
            self.atoms.targets_property,
            x11rb::CURRENT_TIME,
        )?;
        Ok(())
    }

    fn converted(
        &mut self,
        x: &X11,
        notify: &SelectionNotifyEvent,
        out: &mut Vec<ClipboardEvent>,
    ) -> Result<()> {
        if notify.requestor != self.window || notify.selection != self.atoms.clipboard {
            return Ok(());
        }
        if notify.target == self.atoms.targets {
            let Some(token) = self.asking.take() else {
                return Ok(());
            };
            let targets = if notify.property == x11rb::NONE {
                Vec::new()
            } else {
                let reply = x
                    .conn
                    .get_property(
                        true,
                        self.window,
                        self.atoms.targets_property,
                        AtomEnum::ATOM,
                        0,
                        4096,
                    )?
                    .reply()?;
                reply.value32().map(Iterator::collect).unwrap_or_default()
            };
            if token != self.token {
                return Ok(());
            }
            self.targets = targets;
            let secret = self.targets.contains(&self.atoms.password_hint);
            let formats = if secret {
                Vec::new()
            } else {
                WIRE.into_iter()
                    .filter(|wire| self.source(wire).is_some())
                    .map(String::from)
                    .collect()
            };
            out.push(ClipboardEvent::Changed {
                token: self.token,
                formats,
            });
            return Ok(());
        }
        let Some(flight) = self
            .in_flight
            .as_mut()
            .filter(|flight| flight.read.target == notify.target)
        else {
            return Ok(());
        };
        if notify.property == x11rb::NONE {
            let read = flight.read.read;
            self.in_flight = None;
            out.push(ClipboardEvent::Read {
                read,
                data: Err("the program that copied refused the format".into()),
            });
            return self.next_read(x);
        }
        let limit = flight.read.limit;
        let reply = x
            .conn
            .get_property(
                true,
                self.window,
                self.atoms.property,
                AtomEnum::ANY,
                0,
                u32::try_from(limit / 4 + 1).unwrap_or(u32::MAX),
            )?
            .reply()?;
        if reply.type_ == self.atoms.incr {
            // The owner sends the rest in pieces, each a new value of the property.
            flight.pieces = Some(Vec::new());
            return Ok(());
        }
        let done = if reply.bytes_after > 0 || reply.value.len() > limit {
            Err(format!(
                "the copy is larger than the {} MB limit",
                limit >> 20
            ))
        } else {
            Ok(reply.value)
        };
        self.finish(x, done, out)
    }

    fn property(
        &mut self,
        x: &X11,
        event: &xproto::PropertyNotifyEvent,
        out: &mut Vec<ClipboardEvent>,
    ) -> Result<()> {
        // A requestor took a piece: send the next.
        if event.state == Property::DELETE
            && let Some(outgoing) = self.sending.get_mut(&(event.window, event.atom))
        {
            let end = (outgoing.sent + PIECE).min(outgoing.data.len());
            let piece = outgoing.data[outgoing.sent..end].to_vec();
            outgoing.sent = end;
            outgoing.last = Instant::now();
            let request = outgoing.request;
            if piece.is_empty() {
                self.sending.remove(&(event.window, event.atom));
            }
            x.conn.change_property8(
                PropMode::REPLACE,
                request.requestor,
                request.property,
                request.target,
                &piece,
            )?;
            return Ok(());
        }
        // The owner of a copy sent a piece.
        if event.window != self.window
            || event.atom != self.atoms.property
            || event.state != Property::NEW_VALUE
        {
            return Ok(());
        }
        let Some(flight) = self.in_flight.as_mut() else {
            return Ok(());
        };
        let Some(pieces) = flight.pieces.as_mut() else {
            return Ok(());
        };
        let reply = x
            .conn
            .get_property(
                true,
                self.window,
                self.atoms.property,
                AtomEnum::ANY,
                0,
                u32::MAX / 4,
            )?
            .reply()?;
        flight.started = Instant::now();
        if !reply.value.is_empty() {
            pieces.extend_from_slice(&reply.value);
            if pieces.len() > flight.read.limit {
                let limit = flight.read.limit;
                return self.finish(
                    x,
                    Err(format!(
                        "the copy is larger than the {} MB limit",
                        limit >> 20
                    )),
                    out,
                );
            }
            return Ok(());
        }
        let data = std::mem::take(pieces);
        self.finish(x, Ok(data), out)
    }

    /// Ends the read in flight with `data`, and starts the next.
    fn finish(
        &mut self,
        x: &X11,
        data: std::result::Result<Vec<u8>, String>,
        out: &mut Vec<ClipboardEvent>,
    ) -> Result<()> {
        let Some(flight) = self.in_flight.take() else {
            return Ok(());
        };
        let data = data.map(|bytes| match flight.read.format {
            format::TEXT if flight.read.target == xproto::Atom::from(AtomEnum::STRING) => {
                // STRING is Latin-1.
                bytes
                    .iter()
                    .map(|&byte| char::from(byte))
                    .collect::<String>()
                    .into_bytes()
            }
            format::TEXT | format::HTML => decode_text(&bytes).into_bytes(),
            FILES => uris::paths_text(&bytes),
            _ => bytes,
        });
        out.push(ClipboardEvent::Read {
            read: flight.read.read,
            data,
        });
        self.next_read(x)
    }

    fn next_read(&mut self, x: &X11) -> Result<()> {
        if self.in_flight.is_some() {
            return Ok(());
        }
        let Some(read) = self.queued.pop_front() else {
            return Ok(());
        };
        x.conn.convert_selection(
            self.window,
            self.atoms.clipboard,
            read.target,
            self.atoms.property,
            x11rb::CURRENT_TIME,
        )?;
        self.in_flight = Some(InFlight {
            read,
            started: Instant::now(),
            pieces: None,
        });
        Ok(())
    }

    fn requested(
        &mut self,
        x: &X11,
        event: &xproto::SelectionRequestEvent,
        out: &mut Vec<ClipboardEvent>,
    ) -> Result<()> {
        if event.owner != self.window || event.selection != self.atoms.clipboard {
            return Ok(());
        }
        let request = Request {
            requestor: event.requestor,
            target: event.target,
            // Clients older than ICCCM 2 leave the property out and mean the target.
            property: if event.property == x11rb::NONE {
                event.target
            } else {
                event.property
            },
            time: event.time,
        };
        if event.target == self.atoms.targets {
            let mut targets = vec![self.atoms.targets, self.atoms.timestamp];
            for wire in &self.offered {
                match wire.as_str() {
                    format::TEXT => targets.extend(&self.atoms.text),
                    format::HTML => targets.push(self.atoms.html),
                    format::PNG => targets.push(self.atoms.png),
                    FILES => targets.extend(&self.atoms.files),
                    _ => {}
                }
            }
            x.conn.change_property32(
                PropMode::REPLACE,
                request.requestor,
                request.property,
                AtomEnum::ATOM,
                &targets,
            )?;
            return self.notify(x, request, request.property);
        }
        if event.target == self.atoms.timestamp {
            x.conn.change_property32(
                PropMode::REPLACE,
                request.requestor,
                request.property,
                AtomEnum::INTEGER,
                &[request.time],
            )?;
            return self.notify(x, request, request.property);
        }
        let Some(wire) = self.wire_of(event.target) else {
            return self.notify(x, request, x11rb::NONE);
        };
        self.next_paste += 1;
        self.waiting.insert(self.next_paste, request);
        out.push(ClipboardEvent::PasteWanted {
            paste: self.next_paste,
            format: wire.to_owned(),
        });
        Ok(())
    }

    /// The peer's data in the wire format, as the requested target holds it.
    fn convert_out(&self, target: Atom, data: Vec<u8>) -> Vec<u8> {
        if target == xproto::Atom::from(AtomEnum::STRING) {
            // STRING is Latin-1: what it cannot hold becomes a question mark.
            return String::from_utf8_lossy(&data)
                .chars()
                .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
                .collect();
        }
        if let Some(at) = self.atoms.files.iter().position(|atom| *atom == target) {
            return uris::from_paths_text(uris::TYPES[at], &data);
        }
        data
    }

    /// Writes `data` into the requestor's property, in pieces when large, and tells it.
    fn reply(&mut self, x: &X11, request: Request, data: Vec<u8>) -> Result<()> {
        if data.len() <= PIECE {
            x.conn.change_property8(
                PropMode::REPLACE,
                request.requestor,
                request.property,
                request.target,
                &data,
            )?;
            return self.notify(x, request, request.property);
        }
        // INCR: announce the size, then send a piece each time the requestor deletes the last.
        x.conn.change_window_attributes(
            request.requestor,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        x.conn.change_property32(
            PropMode::REPLACE,
            request.requestor,
            request.property,
            self.atoms.incr,
            &[u32::try_from(data.len()).unwrap_or(u32::MAX)],
        )?;
        self.sending.insert(
            (request.requestor, request.property),
            Outgoing {
                request,
                data,
                sent: 0,
                last: Instant::now(),
            },
        );
        self.notify(x, request, request.property)
    }

    /// Tells the requestor its conversion is done, in `property`, or refused with NONE.
    fn notify(&self, x: &X11, request: Request, property: Atom) -> Result<()> {
        let event = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: self.atoms.clipboard,
            target: request.target,
            property,
        };
        x.conn
            .send_event(false, request.requestor, EventMask::NO_EVENT, event)?;
        Ok(())
    }
}

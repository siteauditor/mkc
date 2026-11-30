//! Receives captured input through a libei receiver context, such as the socket InputCapture's
//! `ConnectToEIS` returns.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

use anyhow::{Context as _, Result};
use futures_util::StreamExt;
use mkc_core::input::InputEvent;
use mkc_proto::HidUsage;
use reis::ei;
use reis::event::{Connection, DeviceCapability, EiEvent};
use reis::tokio::EiConvertEventStream;

use super::button_from_evdev;

/// A libei receiver: the compositor sends the input it captures.
pub struct EiReceiver {
    connection: Connection,
    events: EiConvertEventStream,
}

/// One item of captured input.
#[derive(Debug, Clone, PartialEq)]
pub enum Received {
    /// An input event, translated to mkc's model.
    Input(InputEvent),
    /// The end of a group of events that happened together.
    Frame,
    /// The compositor started sending captured input.
    Started,
    /// The compositor stopped sending captured input.
    Stopped,
    /// An event mkc does not forward, described for diagnostics.
    Ignored(String),
    /// A seat or device came, went, paused or resumed, described for diagnostics.
    Lifecycle(String),
}

impl EiReceiver {
    /// Performs the libei handshake as a receiver on an EIS socket.
    pub async fn connect(socket: OwnedFd, name: &str) -> Result<Self> {
        let stream = UnixStream::from(socket);
        stream.set_nonblocking(true)?;
        let context = ei::Context::new(stream)?;
        let (connection, events) = context
            .handshake_tokio(name, ei::handshake::ContextType::Receiver)
            .await
            .context("libei handshake")?;
        Ok(Self { connection, events })
    }

    /// Waits for the next item, or returns `None` once the server disconnects.
    pub async fn next(&mut self) -> Result<Option<Received>> {
        loop {
            let Some(event) = self.events.next().await else {
                return Ok(None);
            };
            match event.context("reading from the EIS server")? {
                EiEvent::SeatAdded(added) => {
                    added.seat.bind_capabilities(
                        DeviceCapability::Pointer
                            | DeviceCapability::Button
                            | DeviceCapability::Scroll
                            | DeviceCapability::Keyboard,
                    );
                    self.connection.flush()?;
                    let name = added.seat.name().unwrap_or("unnamed");
                    return Ok(Some(Received::Lifecycle(format!("seat {name} bound"))));
                }
                EiEvent::Disconnected(_) => return Ok(None),
                event => {
                    if let Some(received) = translate(event) {
                        return Ok(Some(received));
                    }
                }
            }
        }
    }
}

/// Translates one libei event; bookkeeping without diagnostic value yields nothing.
fn translate(event: EiEvent) -> Option<Received> {
    let lifecycle = |what: &str, device: &reis::event::Device| {
        let capabilities: Vec<String> = [
            DeviceCapability::Pointer,
            DeviceCapability::PointerAbsolute,
            DeviceCapability::Button,
            DeviceCapability::Scroll,
            DeviceCapability::Keyboard,
            DeviceCapability::Touch,
            DeviceCapability::Text,
        ]
        .into_iter()
        .filter(|&capability| device.has_capability(capability))
        .map(|capability| format!("{capability:?}"))
        .collect();
        Received::Lifecycle(format!(
            "device {} {what} ({})",
            device.name().unwrap_or("unnamed"),
            capabilities.join(", ")
        ))
    };
    let input = match event {
        EiEvent::DeviceAdded(added) => return Some(lifecycle("added", &added.device)),
        EiEvent::DeviceResumed(resumed) => return Some(lifecycle("resumed", &resumed.device)),
        EiEvent::DevicePaused(paused) => return Some(lifecycle("paused", &paused.device)),
        EiEvent::DeviceRemoved(removed) => return Some(lifecycle("removed", &removed.device)),
        EiEvent::DeviceStartEmulating(_) => return Some(Received::Started),
        EiEvent::DeviceStopEmulating(_) => return Some(Received::Stopped),
        EiEvent::Frame(_) => return Some(Received::Frame),
        EiEvent::PointerMotion(motion) => InputEvent::PointerMotion {
            dx: motion.dx.into(),
            dy: motion.dy.into(),
        },
        EiEvent::Button(button) => match button_from_evdev(button.button) {
            Some(code) => InputEvent::Button {
                button: code,
                pressed: button.state == ei::button::ButtonState::Press,
            },
            None => return Some(Received::Ignored(format!("button {:#x}", button.button))),
        },
        EiEvent::ScrollDelta(scroll) => InputEvent::ScrollSmooth {
            dx: scroll.dx.into(),
            dy: scroll.dy.into(),
        },
        EiEvent::ScrollDiscrete(scroll) => InputEvent::ScrollDiscrete {
            x120: scroll.discrete_dx,
            y120: scroll.discrete_dy,
        },
        EiEvent::ScrollStop(stop) => InputEvent::ScrollStop {
            x: stop.x,
            y: stop.y,
        },
        // A cancelled scroll ends like a stopped one; whether kinetic scrolling follows is the
        // receiving machine's choice either way.
        EiEvent::ScrollCancel(cancel) => InputEvent::ScrollStop {
            x: cancel.x,
            y: cancel.y,
        },
        EiEvent::KeyboardKey(key) => {
            let usage = u16::try_from(key.key).ok().and_then(HidUsage::from_evdev);
            match usage {
                Some(usage) => InputEvent::Key {
                    key: usage,
                    pressed: key.state == ei::keyboard::KeyState::Press,
                },
                None => return Some(Received::Ignored(format!("evdev key {}", key.key))),
            }
        }
        EiEvent::PointerMotionAbsolute(_) => {
            return Some(Received::Ignored("absolute pointer motion".into()));
        }
        EiEvent::TouchDown(_)
        | EiEvent::TouchMotion(_)
        | EiEvent::TouchUp(_)
        | EiEvent::TouchCancel(_) => return Some(Received::Ignored("touch".into())),
        _ => return None,
    };
    Some(Received::Input(input))
}

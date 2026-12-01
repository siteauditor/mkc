//! Injects input through a libei sender context, such as the socket RemoteDesktop's
//! `ConnectToEIS` returns.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use futures_util::{FutureExt, StreamExt};
use mkc_core::input::InputEvent;
use mkc_core::layout::Rect;
use reis::ei;
use reis::event::{Connection, Device, DeviceCapability, EiEvent};
use reis::tokio::EiConvertEventStream;

use super::{button_to_evdev, monotonic_us};

/// A libei sender: the compositor offers devices, and mkc emulates input on them.
pub struct EiSender {
    connection: Connection,
    events: EiConvertEventStream,
    devices: Vec<SenderDevice>,
    /// Increases with every emulation sequence, as libei requires.
    sequence: u32,
    /// The locked modifiers, as the compositor last reported them.
    locked: Option<u32>,
}

/// XKB's Lock modifier, which Caps Lock locks, in every standard keymap.
const LOCK: u32 = 1 << 1;
/// XKB's Mod2 modifier, which Num Lock locks, in every standard keymap.
const MOD2: u32 = 1 << 4;

struct SenderDevice {
    device: Device,
    resumed: bool,
    emulating: bool,
}

impl EiSender {
    /// Performs the libei handshake as a sender on an EIS socket.
    pub async fn connect(socket: OwnedFd, name: &str) -> Result<Self> {
        let stream = UnixStream::from(socket);
        stream.set_nonblocking(true)?;
        let context = ei::Context::new(stream)?;
        let (connection, events) = context
            .handshake_tokio(name, ei::handshake::ContextType::Sender)
            .await
            .context("libei handshake")?;
        Ok(Self {
            connection,
            events,
            devices: Vec::new(),
            sequence: 0,
            locked: None,
        })
    }

    /// Whether Caps Lock and Num Lock are on, once the compositor said; Scroll Lock is never.
    pub fn locks(&self) -> Option<mkc_proto::message::Locks> {
        self.locked.map(|locked| mkc_proto::message::Locks {
            caps: locked & LOCK != 0,
            num: locked & MOD2 != 0,
            scroll: false,
        })
    }

    /// Handles server events until resumed devices offer every capability in `needed`.
    pub async fn wait_until_ready(
        &mut self,
        needed: &[DeviceCapability],
        timeout: Duration,
    ) -> Result<()> {
        let wait = async {
            while !needed.iter().all(|&capability| self.can_send(capability)) {
                let event = self
                    .events
                    .next()
                    .await
                    .context("the EIS server closed the connection")?
                    .context("reading from the EIS server")?;
                self.handle(event)?;
            }
            anyhow::Ok(())
        };
        tokio::time::timeout(timeout, wait)
            .await
            .with_context(|| format!("no resumed device offers {needed:?}"))?
    }

    /// Sends one event, as its own frame, on a resumed device that can carry it.
    pub fn send(&mut self, event: InputEvent) -> Result<()> {
        self.handle_pending()?;
        let capability = match event {
            InputEvent::PointerMotion { .. } => DeviceCapability::Pointer,
            InputEvent::Button { .. } => DeviceCapability::Button,
            InputEvent::ScrollDiscrete { .. }
            | InputEvent::ScrollSmooth { .. }
            | InputEvent::ScrollStop { .. } => DeviceCapability::Scroll,
            InputEvent::Key { .. } => DeviceCapability::Keyboard,
        };
        let (device, serial) = self.emulating(capability)?;
        match event {
            InputEvent::PointerMotion { dx, dy } => {
                interface::<ei::Pointer>(&device)?.motion_relative(dx as f32, dy as f32);
            }
            InputEvent::Button { button, pressed } => {
                let code = button_to_evdev(button)
                    .with_context(|| format!("{button:?} has no evdev code"))?;
                let state = if pressed {
                    ei::button::ButtonState::Press
                } else {
                    ei::button::ButtonState::Released
                };
                interface::<ei::Button>(&device)?.button(code, state);
            }
            InputEvent::ScrollDiscrete { x120, y120 } => {
                interface::<ei::Scroll>(&device)?.scroll_discrete(x120, y120);
            }
            InputEvent::ScrollSmooth { dx, dy } => {
                interface::<ei::Scroll>(&device)?.scroll(dx as f32, dy as f32);
            }
            InputEvent::ScrollStop { x, y } => {
                interface::<ei::Scroll>(&device)?.scroll_stop(u32::from(x), u32::from(y), 0);
            }
            InputEvent::Key { key, pressed } => {
                let code = key
                    .to_evdev()
                    .with_context(|| format!("{key:?} has no evdev code"))?;
                let state = if pressed {
                    ei::keyboard::KeyState::Press
                } else {
                    ei::keyboard::KeyState::Released
                };
                interface::<ei::Keyboard>(&device)?.key(u32::from(code), state);
            }
        }
        device.device().frame(serial, monotonic_us());
        self.connection.flush()?;
        Ok(())
    }

    /// Moves the pointer to `(x, y)` in the compositor's logical coordinates, on a resumed
    /// absolute pointer whose regions hold the point.
    pub fn send_absolute(&mut self, x: f64, y: f64) -> Result<()> {
        self.handle_pending()?;
        let (device, serial) = self.emulating(DeviceCapability::PointerAbsolute)?;
        interface::<ei::PointerAbsolute>(&device)?.motion_absolute(x as f32, y as f32);
        device.device().frame(serial, monotonic_us());
        self.connection.flush()?;
        Ok(())
    }

    /// The monitors, as the regions of the resumed absolute pointers, in the compositor's logical
    /// coordinates.
    pub fn regions(&self) -> Vec<Rect> {
        self.devices
            .iter()
            .filter(|target| {
                target.resumed
                    && target
                        .device
                        .has_capability(DeviceCapability::PointerAbsolute)
            })
            .flat_map(|target| target.device.regions())
            .map(|region| Rect {
                x: i32::try_from(region.x).unwrap_or(i32::MAX),
                y: i32::try_from(region.y).unwrap_or(i32::MAX),
                width: i32::try_from(region.width).unwrap_or(i32::MAX),
                height: i32::try_from(region.height).unwrap_or(i32::MAX),
            })
            .collect()
    }

    /// Handles the server events that have arrived, so that pauses, resumes and new devices
    /// take effect while mkc sends nothing.
    pub fn pump(&mut self) -> Result<()> {
        self.handle_pending()
    }

    /// A resumed device with `capability`, emulating from now on, and the serial to send with.
    fn emulating(&mut self, capability: DeviceCapability) -> Result<(Device, u32)> {
        let serial = self.connection.serial();
        let Some(target) = self
            .devices
            .iter_mut()
            .find(|target| target.resumed && target.device.has_capability(capability))
        else {
            bail!("no resumed device offers {capability:?}");
        };
        if !target.emulating {
            self.sequence += 1;
            target
                .device
                .device()
                .start_emulating(serial, self.sequence);
            target.emulating = true;
        }
        Ok((target.device.clone(), serial))
    }

    /// Ends emulation on every device, telling the compositor this burst of input is over.
    pub fn stop(&mut self) -> Result<()> {
        let serial = self.connection.serial();
        for target in &mut self.devices {
            if target.emulating {
                target.device.device().stop_emulating(serial);
                target.emulating = false;
            }
        }
        self.connection.flush()?;
        Ok(())
    }

    /// Whether a resumed device offers `capability`.
    pub fn can_send(&self, capability: DeviceCapability) -> bool {
        self.devices
            .iter()
            .any(|target| target.resumed && target.device.has_capability(capability))
    }

    /// Handles the server events that have already arrived, without waiting for more.
    fn handle_pending(&mut self) -> Result<()> {
        while let Some(next) = self.events.next().now_or_never() {
            let event = next
                .context("the EIS server closed the connection")?
                .context("reading from the EIS server")?;
            self.handle(event)?;
        }
        Ok(())
    }

    fn handle(&mut self, event: EiEvent) -> Result<()> {
        match event {
            EiEvent::SeatAdded(added) => {
                added.seat.bind_capabilities(
                    DeviceCapability::Pointer
                        | DeviceCapability::PointerAbsolute
                        | DeviceCapability::Button
                        | DeviceCapability::Scroll
                        | DeviceCapability::Keyboard,
                );
                self.connection.flush()?;
            }
            EiEvent::DeviceAdded(added) => self.devices.push(SenderDevice {
                device: added.device,
                resumed: false,
                emulating: false,
            }),
            EiEvent::DeviceResumed(resumed) => {
                if let Some(target) = self.find(&resumed.device) {
                    target.resumed = true;
                }
            }
            EiEvent::DevicePaused(paused) => {
                if let Some(target) = self.find(&paused.device) {
                    target.resumed = false;
                    target.emulating = false;
                }
            }
            EiEvent::DeviceRemoved(removed) => {
                self.devices
                    .retain(|target| target.device != removed.device);
            }
            EiEvent::KeyboardModifiers(modifiers) => self.locked = Some(modifiers.locked),
            EiEvent::Disconnected(disconnected) => bail!(
                "the EIS server disconnected ({:?}): {}",
                disconnected.reason,
                disconnected.explanation.unwrap_or_default()
            ),
            _ => {}
        }
        Ok(())
    }

    fn find(&mut self, device: &Device) -> Option<&mut SenderDevice> {
        self.devices
            .iter_mut()
            .find(|target| target.device == *device)
    }
}

fn interface<T: ei::Interface>(device: &Device) -> Result<T> {
    device.interface::<T>().with_context(|| {
        format!(
            "device {:?} lacks the {} interface",
            device.name().unwrap_or("unnamed"),
            T::NAME
        )
    })
}

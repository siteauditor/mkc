//! InputCapture: once the pointer pushes against a barrier at a desktop edge, the compositor
//! hands the local input to mkc over libei, until mkc releases it.
//!
//! Version 2 of the portal persists grants like RemoteDesktop does. Version 1, all GNOME 50
//! offers, asks for consent on every session.

use std::os::fd::OwnedFd;

use anyhow::{Result, ensure};
use ashpd::desktop::input_capture::{
    Barrier, BarrierID, BarrierPosition, Capabilities, CreateSessionOptions, InputCapture,
    ReleaseOptions, StartOptions,
};
use ashpd::desktop::{PersistMode, Session};
use futures_util::{Stream, StreamExt};

use super::barriers::{Edge, Rect, Segment, edge_segments};
use crate::TokenStore;

/// A capture session with barriers along one desktop edge, not yet enabled.
pub struct CaptureSession {
    portal: InputCapture,
    session: Session<InputCapture>,
    version: u32,
    zones: Vec<Rect>,
    barriers: Vec<Segment>,
}

/// Capture began: the pointer pushed against a barrier.
#[derive(Debug, Clone, Copy)]
pub struct Activation {
    /// Identifies this capture to `release`.
    pub id: Option<u32>,
    /// Where the pointer was when capture began.
    pub cursor: Option<(f64, f64)>,
}

/// Why capture ended or will not resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interruption {
    /// The compositor ended the current capture itself.
    Deactivated,
    /// The compositor disabled the session, for example because the monitors changed.
    Disabled,
}

impl CaptureSession {
    /// Starts a session for the keyboard and pointer and sets barriers along `edge`.
    pub async fn start(edge: Edge) -> Result<Self> {
        super::register_app().await?;
        let portal = InputCapture::new().await?;
        let version = portal.version();
        let capabilities = Capabilities::KEYBOARD | Capabilities::POINTER;
        let session = if version >= 2 {
            let tokens = TokenStore::new("input-capture")?;
            let session = portal.create_session2(Default::default()).await?;
            let started = portal
                .start(
                    &session,
                    None,
                    StartOptions::default()
                        .set_capabilities(capabilities)
                        .set_persist_mode(PersistMode::ExplicitlyRevoked)
                        .set_restore_token(tokens.load()),
                )
                .await?
                .response()?;
            match started.restore_token() {
                Some(token) => tokens.save(token)?,
                None => tokens.clear()?,
            }
            session
        } else {
            let options = CreateSessionOptions::default().set_capabilities(capabilities);
            portal.create_session(None, options).await?.0
        };

        let zones = portal
            .zones(&session, Default::default())
            .await?
            .response()?;
        let rects: Vec<Rect> = zones
            .regions()
            .iter()
            .map(|region| Rect {
                x: region.x_offset(),
                y: region.y_offset(),
                width: i32::try_from(region.width()).unwrap_or(i32::MAX),
                height: i32::try_from(region.height()).unwrap_or(i32::MAX),
            })
            .collect();
        let segments = edge_segments(&rects, edge);
        ensure!(
            !segments.is_empty(),
            "every stretch of the {edge:?} edge borders another monitor"
        );
        let barriers: Vec<Barrier> = segments
            .iter()
            .zip(1..)
            .filter_map(|(segment, id)| {
                let position = BarrierPosition::new(segment.x1, segment.y1, segment.x2, segment.y2);
                Some(Barrier::new(BarrierID::new(id)?, position))
            })
            .collect();
        let response = portal
            .set_pointer_barriers(&session, &barriers, zones.zone_set(), Default::default())
            .await?
            .response()?;
        let failed = response.failed_barriers();
        let accepted: Vec<Segment> = segments
            .iter()
            .zip(1..)
            .filter(|(_, id)| !failed.iter().any(|failed| failed.get() == *id))
            .map(|(segment, _)| *segment)
            .collect();
        ensure!(
            !accepted.is_empty(),
            "the compositor rejected every barrier on the {edge:?} edge"
        );
        Ok(Self {
            portal,
            session,
            version,
            zones: rects,
            barriers: accepted,
        })
    }

    /// The portal's interface version.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// The monitors, in the compositor's logical coordinates.
    pub fn zones(&self) -> &[Rect] {
        &self.zones
    }

    /// The barriers the compositor accepted.
    pub fn barriers(&self) -> &[Segment] {
        &self.barriers
    }

    /// Opens the libei socket that captured input arrives on.
    pub async fn connect_to_eis(&self) -> Result<OwnedFd> {
        Ok(self
            .portal
            .connect_to_eis(&self.session, Default::default())
            .await?)
    }

    /// Arms the barriers.
    pub async fn enable(&self) -> Result<()> {
        Ok(self
            .portal
            .enable(&self.session, Default::default())
            .await?)
    }

    /// Disarms the barriers.
    pub async fn disable(&self) -> Result<()> {
        Ok(self
            .portal
            .disable(&self.session, Default::default())
            .await?)
    }

    /// Activations of this process's capture sessions. The portal sends a session's signals to
    /// its owner only, and mkc runs one capture session at a time.
    pub async fn activations(&self) -> Result<impl Stream<Item = Activation>> {
        let activated = self.portal.receive_activated().await?;
        Ok(activated.map(|activated| Activation {
            id: activated.activation_id(),
            cursor: activated
                .cursor_position()
                .map(|(x, y)| (f64::from(x), f64::from(y))),
        }))
    }

    /// The compositor ending a capture or disabling the session on its own.
    pub async fn interruptions(&self) -> Result<impl Stream<Item = Interruption>> {
        let deactivated = self
            .portal
            .receive_deactivated()
            .await?
            .map(|_| Interruption::Deactivated);
        let disabled = self
            .portal
            .receive_disabled()
            .await?
            .map(|_| Interruption::Disabled);
        Ok(futures_util::stream::select(deactivated, disabled))
    }

    /// Hands the input back to the desktop, with the pointer at `cursor`.
    pub async fn release(&self, activation: &Activation, cursor: Option<(f64, f64)>) -> Result<()> {
        let options = ReleaseOptions::default()
            .set_activation_id(activation.id)
            .set_cursor_position(cursor);
        Ok(self.portal.release(&self.session, options).await?)
    }

    /// Ends the session, which also ends any capture in progress.
    pub async fn close(&self) -> Result<()> {
        Ok(self.session.close().await?)
    }
}

/// A point just inside the desktop from where capture began on `edge`, for `release`.
pub fn inside_from(edge: Edge, (x, y): (f64, f64)) -> (f64, f64) {
    const INSET: f64 = 2.0;
    match edge {
        Edge::Left => (x + INSET, y),
        Edge::Right => (x - INSET, y),
        Edge::Top => (x, y + INSET),
        Edge::Bottom => (x, y - INSET),
    }
}

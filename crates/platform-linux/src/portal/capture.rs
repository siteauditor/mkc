//! InputCapture: once the pointer pushes against a barrier at a desktop edge, the compositor
//! hands the local input to mkc over libei, until mkc releases it.
//!
//! Version 2 of the portal persists grants like RemoteDesktop does. Version 1, all GNOME 50
//! offers, asks for consent on every session.

use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Result, ensure};
use ashpd::desktop::input_capture::{
    ActivatedBarrier, Barrier, BarrierID, BarrierPosition, Capabilities, CreateSessionOptions,
    InputCapture, ReleaseOptions, StartOptions,
};
use ashpd::desktop::{PersistMode, Session};
use futures_util::{Stream, StreamExt};

use super::barriers::{Edge, Rect, Segment, edge_segments};
use crate::TokenStore;

/// A capture session with barriers along desktop edges, not yet enabled.
pub struct CaptureSession {
    portal: InputCapture,
    session: Session<InputCapture>,
    version: u32,
    /// The monitors and barriers, which [`CaptureSession::set_edges`] replaces while the
    /// activation stream reads them.
    state: Arc<Mutex<Barriers>>,
}

#[derive(Debug, Default)]
struct Barriers {
    /// The monitors, in the compositor's logical coordinates.
    zones: Vec<Rect>,
    /// Each accepted barrier's ID, edge and position.
    accepted: Vec<(u32, Edge, Segment)>,
    /// The ID the next barrier gets.
    next_id: u32,
}

/// Capture began: the pointer pushed against a barrier.
#[derive(Debug, Clone, Copy)]
pub struct Activation {
    /// Identifies this capture to `release`.
    pub id: Option<u32>,
    /// Where the pointer was when capture began.
    pub cursor: Option<(f64, f64)>,
    /// The edge whose barrier the pointer pushed, when the compositor says which.
    pub edge: Option<Edge>,
}

/// Why capture ended or will not resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interruption {
    /// The compositor ended the current capture itself.
    Deactivated,
    /// The compositor disabled the session, for example because the monitors changed.
    Disabled,
    /// The monitors changed: the barriers must be set again along the new ones.
    ZonesChanged,
}

impl CaptureSession {
    /// Starts a session for the keyboard and pointer and sets barriers along `edges`.
    pub async fn start(edges: &[Edge]) -> Result<Self> {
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

        let capture = Self {
            portal,
            session,
            version,
            state: Arc::new(Mutex::new(Barriers {
                next_id: 1,
                ..Barriers::default()
            })),
        };
        capture.set_edges(edges).await?;
        Ok(capture)
    }

    /// Replaces the barriers with ones along `edges`, on the monitors as they are now. A
    /// running session takes new barriers without asking the user again.
    pub async fn set_edges(&self, edges: &[Edge]) -> Result<()> {
        let zones = self
            .portal
            .zones(&self.session, Default::default())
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
        // IDs never repeat within a session, so a late activation of an old barrier cannot pass
        // for a new one.
        let first_id = self.state().next_id;
        let planned: Vec<(u32, Edge, Segment)> = edges
            .iter()
            .flat_map(|&edge| {
                edge_segments(&rects, edge)
                    .into_iter()
                    .map(move |segment| (edge, segment))
            })
            .zip(first_id..)
            .map(|((edge, segment), id)| (id, edge, segment))
            .collect();
        ensure!(
            edges.is_empty() || !planned.is_empty(),
            "every stretch of the {edges:?} edges borders another monitor"
        );
        let barriers: Vec<Barrier> = planned
            .iter()
            .filter_map(|&(id, _, segment)| {
                let position = BarrierPosition::new(segment.x1, segment.y1, segment.x2, segment.y2);
                Some(Barrier::new(BarrierID::new(id)?, position))
            })
            .collect();
        let response = self
            .portal
            .set_pointer_barriers(
                &self.session,
                &barriers,
                zones.zone_set(),
                Default::default(),
            )
            .await?
            .response()?;
        let failed = response.failed_barriers();
        let used = u32::try_from(planned.len()).unwrap_or(u32::MAX);
        let accepted: Vec<(u32, Edge, Segment)> = planned
            .into_iter()
            .filter(|(id, _, _)| !failed.iter().any(|failed| failed.get() == *id))
            .collect();
        ensure!(
            edges.is_empty() || !accepted.is_empty(),
            "the compositor rejected every barrier on the {edges:?} edges"
        );
        let mut state = self.state();
        state.zones = rects;
        state.accepted = accepted;
        state.next_id = first_id.saturating_add(used);
        Ok(())
    }

    fn state(&self) -> MutexGuard<'_, Barriers> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The portal's interface version.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// The monitors, in the compositor's logical coordinates.
    pub fn zones(&self) -> Vec<Rect> {
        self.state().zones.clone()
    }

    /// The barriers the compositor accepted, with their edges.
    pub fn barriers(&self) -> Vec<(Edge, Segment)> {
        self.state()
            .accepted
            .iter()
            .map(|&(_, edge, segment)| (edge, segment))
            .collect()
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
        let state = Arc::clone(&self.state);
        Ok(activated.map(move |activated| Activation {
            id: activated.activation_id(),
            cursor: activated
                .cursor_position()
                .map(|(x, y)| (f64::from(x), f64::from(y))),
            edge: match activated.barrier_id() {
                Some(ActivatedBarrier::Barrier(barrier)) => state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .accepted
                    .iter()
                    .find(|(id, _, _)| *id == barrier.get())
                    .map(|&(_, edge, _)| edge),
                _ => None,
            },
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
        let zones = self
            .portal
            .receive_zones_changed()
            .await?
            .map(|_| Interruption::ZonesChanged);
        Ok(futures_util::stream::select(
            futures_util::stream::select(deactivated, disabled),
            zones,
        ))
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

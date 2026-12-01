//! What `mkc status` and the tray report about the running agent.

use std::fmt;

use mkc_core::tray::Tone;
use serde::{Deserialize, Serialize};

use crate::config::ClipboardConfig;
use crate::engine::{PeerState, Pointer};
use crate::pairing::NearbyMachine;

/// The running agent's state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// This machine's name, as its peers see it.
    pub name: String,
    pub version: String,
    pub fingerprint: String,
    pub port: u16,
    /// This machine's monitors, once the desktop has started.
    #[serde(default)]
    pub monitors: Vec<mkc_proto::message::Monitor>,
    /// Seconds since the agent started.
    pub uptime_s: u64,
    /// The desktop has not finished starting, perhaps because it asks for consent.
    pub starting: bool,
    pub pointer: Pointer,
    pub peers: Vec<PeerState>,
    /// Other machines running mkc on the local network.
    #[serde(default)]
    pub nearby: Vec<NearbyMachine>,
    /// How this machine shares the clipboard.
    #[serde(default)]
    pub clipboard: ClipboardConfig,
    /// mkc runs as the system account, started by its Windows service.
    #[serde(default)]
    pub system: bool,
    /// The agent's log file, when it writes one.
    pub log: Option<String>,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "mkc {} on \"{}\", running for {}",
            self.version,
            self.name,
            duration(self.uptime_s)
        )?;
        writeln!(f, "Key:      {}", self.fingerprint)?;
        if self.system {
            writeln!(
                f,
                "Runs as:  the Windows service, so it reaches the lock screen and admin prompts"
            )?;
        }
        writeln!(f, "Listens:  UDP {}", self.port)?;
        if !self.monitors.is_empty() {
            let screens: Vec<String> = self
                .monitors
                .iter()
                .map(|monitor| {
                    format!(
                        "{}x{} at ({}, {})",
                        monitor.width, monitor.height, monitor.x, monitor.y
                    )
                })
                .collect();
            writeln!(f, "Screens:  {}", screens.join(", "))?;
        }
        let pointer = match &self.pointer {
            Pointer::Here => "here".to_owned(),
            Pointer::Away { peer } => format!("on {peer}"),
            Pointer::Visiting { peer } => format!("{peer}'s pointer is here"),
        };
        if self.starting {
            writeln!(
                f,
                "Starting: waiting for the desktop, which may be asking for permission"
            )?;
        } else {
            writeln!(f, "Pointer:  {pointer}")?;
        }
        if self.peers.is_empty() {
            writeln!(f, "Peers:    none yet; pair with one using `mkc pair`")?;
        } else {
            writeln!(f, "Peers:")?;
            let width = self
                .peers
                .iter()
                .map(|peer| peer.name.chars().count())
                .max()
                .unwrap_or(0);
            for peer in &self.peers {
                let connection = match (peer.connected, peer.round_trip_ms) {
                    (true, Some(ms)) => format!("connected, round trip {ms:.1} ms"),
                    (true, None) => "connected".to_owned(),
                    (false, _) => "not connected".to_owned(),
                };
                writeln!(
                    f,
                    "  {:<width$}  {:<6} edge  {connection}",
                    peer.name, peer.edge
                )?;
            }
        }
        for (index, machine) in self.nearby.iter().enumerate() {
            let label = if index == 0 { "Nearby:" } else { "" };
            let mut notes = Vec::new();
            if let Some(name) = &machine.paired_as {
                notes.push(format!("paired as {name}"));
            }
            if machine.pairing {
                notes.push("showing a pairing code".to_owned());
            }
            let notes = if notes.is_empty() {
                String::new()
            } else {
                format!(", {}", notes.join(", "))
            };
            writeln!(
                f,
                "{label:<9} {} ({}) at {}{notes}",
                machine.name,
                machine.os,
                machine.addresses.join(", ")
            )?;
        }
        if self.clipboard.share {
            writeln!(
                f,
                "Clipboard: shared, copies up to {} MB",
                self.clipboard.max_mb
            )?;
        } else {
            writeln!(f, "Clipboard: not shared")?;
        }
        if let Some(log) = &self.log {
            writeln!(f, "Log:      {log}")?;
        }
        Ok(())
    }
}

/// A duration in words, coarse enough to read at a glance.
fn duration(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} min", seconds / 60),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

/// The tray's colour and tooltip for the agent's state.
pub fn summary(pointer: &Pointer, peers: &[PeerState]) -> (Tone, String) {
    match pointer {
        Pointer::Away { peer } => (Tone::Away, format!("The pointer is on {peer}")),
        Pointer::Visiting { peer } => (Tone::Away, format!("{peer}'s pointer is here")),
        Pointer::Here => {
            let connected: Vec<&str> = peers
                .iter()
                .filter(|peer| peer.connected)
                .map(|peer| peer.name.as_str())
                .collect();
            if peers.is_empty() {
                (Tone::Alone, "No peers yet: pair with `mkc pair`".to_owned())
            } else if connected.is_empty() {
                (Tone::Alone, "Waiting for peers to connect".to_owned())
            } else {
                (
                    Tone::Connected,
                    format!("Connected to {}", connected.join(", ")),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mkc_core::tray::Tone;

    use super::{Status, duration, summary};
    use crate::config::ClipboardConfig;
    use crate::engine::{PeerState, Pointer};

    fn peer(name: &str, connected: bool) -> PeerState {
        PeerState {
            name: name.into(),
            edge: "right".into(),
            connected,
            round_trip_ms: connected.then_some(0.8),
            fingerprint: String::new(),
            os: None,
            monitors: Vec::new(),
        }
    }

    #[test]
    fn the_tray_tells_the_state_at_a_glance() {
        assert_eq!(summary(&Pointer::Here, &[]).0, Tone::Alone);
        assert_eq!(
            summary(&Pointer::Here, &[peer("laptop", false)]),
            (Tone::Alone, "Waiting for peers to connect".into())
        );
        assert_eq!(
            summary(&Pointer::Here, &[peer("laptop", true), peer("tv", false)]),
            (Tone::Connected, "Connected to laptop".into())
        );
        assert_eq!(
            summary(
                &Pointer::Away {
                    peer: "laptop".into()
                },
                &[peer("laptop", true)]
            ),
            (Tone::Away, "The pointer is on laptop".into())
        );
    }

    #[test]
    fn status_reads_well_and_survives_json() {
        let status = Status {
            name: "desk".into(),
            version: "0.1.0".into(),
            fingerprint: "SHA256:abc".into(),
            port: 24802,
            uptime_s: 7980,
            starting: false,
            pointer: Pointer::Visiting {
                peer: "laptop".into(),
            },
            peers: vec![peer("laptop", true), peer("tv", false)],
            monitors: Vec::new(),
            nearby: Vec::new(),
            clipboard: ClipboardConfig::default(),
            system: true,
            log: Some("/tmp/agent.log".into()),
        };
        let text = status.to_string();
        assert!(
            text.starts_with("mkc 0.1.0 on \"desk\", running for 2 h 13 min\n"),
            "{text}"
        );
        assert!(
            text.contains("Pointer:  laptop's pointer is here\n"),
            "{text}"
        );
        assert!(
            text.contains("  laptop  right  edge  connected, round trip 0.8 ms\n"),
            "{text}"
        );
        assert!(
            text.contains("  tv      right  edge  not connected\n"),
            "{text}"
        );
        assert!(
            text.contains("Clipboard: shared, copies up to 32 MB\n"),
            "{text}"
        );
        assert!(text.contains("Runs as:  the Windows service"), "{text}");
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(serde_json::from_str::<Status>(&json).unwrap(), status);
        assert_eq!(duration(59), "59 s");
        assert_eq!(duration(61), "1 min");
    }
}

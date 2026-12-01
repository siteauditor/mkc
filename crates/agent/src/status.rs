//! What `mkc status` and the tray report about the running agent.

use std::fmt;

use mkc_core::tray::Tone;
use serde::{Deserialize, Serialize};

use crate::config::ClipboardConfig;
use crate::engine::{PeerState, Pointer};
use crate::networks::Network;
use crate::pairing::NearbyMachine;

/// Why mkc is not working, while it waits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stopped {
    /// What went wrong, as one sentence.
    pub reason: String,
    /// Seconds until mkc tries again by itself; `None` when it waits for the user, as after a
    /// refused permission.
    pub retry_in_s: Option<u64>,
}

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
    /// While mkc does not work: why, and when it tries again.
    #[serde(default)]
    pub stopped: Option<Stopped>,
    /// What does not work here, though mkc runs: each a sentence, such as why this machine
    /// cannot send its pointer.
    #[serde(default)]
    pub problems: Vec<String>,
    /// Whether this machine is only ever controlled, never sending its own input.
    #[serde(default)]
    pub receive_only: bool,
    /// The keys that, held together, bring the pointer back, as W3C key codes.
    #[serde(default)]
    pub release_keys: Vec<String>,
    /// Whether mkc announces itself and looks for others on the local network.
    #[serde(default = "yes")]
    pub discovery: bool,
    /// The networks this machine is on, where the system rates them.
    #[serde(default)]
    pub networks: Vec<Network>,
    /// Whether the asking program may pair and change trust: always, except on a Windows
    /// service's pipe without administrator rights.
    #[serde(default = "yes")]
    pub privileged: bool,
    /// Counts the asks to bring the settings window forward: an open window that sees it grow
    /// comes to the front.
    #[serde(default)]
    pub raise: u64,
    /// Whether the pointer is kept on this machine.
    #[serde(default)]
    pub locked: bool,
    /// How the pointer crosses: pixels kept from crossing at each end of an edge, and the
    /// push needed, in milliseconds.
    #[serde(default)]
    pub corner: u32,
    #[serde(default)]
    pub delay_ms: u32,
    /// Whether this machine locks its screen when a paired one locks its own.
    #[serde(default)]
    pub lock_together: bool,
    /// How each paired machine's screen lines up with this one's, by name.
    #[serde(default)]
    pub aligns: Vec<(String, crate::config::Align)>,
    /// The hotkeys: keeping the pointer here, the next machine, and each machine's, by name, as
    /// W3C key codes.
    #[serde(default)]
    pub hotkeys: crate::config::HotkeysConfig,
    #[serde(default)]
    pub peer_hotkeys: Vec<(String, Vec<String>)>,
}

fn yes() -> bool {
    true
}

/// A key combination, as people write it: "Left Ctrl+Shift+Alt+Win".
pub fn keys_in_words(codes: &[String]) -> String {
    let left = codes.iter().all(|code| code.ends_with("Left"));
    let words: Vec<String> = codes
        .iter()
        .map(|code| {
            let base = code.trim_end_matches("Left").trim_end_matches("Right");
            let side = if left || base == code {
                ""
            } else if code.ends_with("Left") {
                "Left "
            } else {
                "Right "
            };
            let name = match base {
                "Control" => "Ctrl".to_owned(),
                "Meta" if cfg!(windows) => "Win".to_owned(),
                "Meta" => "Super".to_owned(),
                other => other
                    .strip_prefix("Key")
                    .or_else(|| other.strip_prefix("Digit"))
                    .unwrap_or(other)
                    .to_owned(),
            };
            format!("{side}{name}")
        })
        .collect();
    let joined = words.join("+");
    if left && codes.len() > 1 {
        format!("left {joined}")
    } else {
        joined
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.name.is_empty() {
            writeln!(
                f,
                "mkc {}, running for {}",
                self.version,
                duration(self.uptime_s)
            )?;
        } else {
            writeln!(
                f,
                "mkc {} on \"{}\", running for {}",
                self.version,
                self.name,
                duration(self.uptime_s)
            )?;
        }
        if let Some(stopped) = &self.stopped {
            match stopped.retry_in_s {
                Some(seconds) => writeln!(
                    f,
                    "Problem:  {}. mkc tries again in {}; `mkc reload` tries now.",
                    stopped.reason,
                    duration(seconds)
                )?,
                None => writeln!(f, "Problem:  {}. `mkc reload` asks again.", stopped.reason)?,
            }
        }
        for problem in &self.problems {
            writeln!(f, "Problem:  {problem}")?;
        }
        if !self.fingerprint.is_empty() {
            writeln!(f, "Key:      {}", self.fingerprint)?;
        }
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
            Pointer::Visiting { peer } => format!("here, controlled from {peer}"),
        };
        if self.stopped.is_some() {
        } else if self.starting {
            writeln!(
                f,
                "Starting: waiting for the desktop, which may be asking for permission"
            )?;
        } else {
            writeln!(f, "Pointer:  {pointer}")?;
        }
        if self.locked {
            writeln!(
                f,
                "Kept:     the pointer stays on this machine: `mkc lock off` lets it cross"
            )?;
        }
        for (what, keys) in [
            ("keep the pointer here", &self.hotkeys.lock),
            ("next machine", &self.hotkeys.next),
        ] {
            if !keys.is_empty() {
                writeln!(f, "Hotkey:   {} for the {what}", keys_in_words(keys))?;
            }
        }
        for (name, keys) in &self.peer_hotkeys {
            if !keys.is_empty() {
                writeln!(f, "Hotkey:   {} for {name}", keys_in_words(keys))?;
            }
        }
        if self.receive_only {
            writeln!(
                f,
                "Mode:     receive only: other machines control this one, never the other way"
            )?;
        } else if !self.release_keys.is_empty() {
            writeln!(
                f,
                "Return:   hold {} to bring the pointer back",
                keys_in_words(&self.release_keys)
            )?;
        }
        if self.peers.is_empty() {
            writeln!(f, "Machines: none paired yet; `mkc pair` pairs one")?;
        } else {
            writeln!(f, "Machines:")?;
            let width = self
                .peers
                .iter()
                .map(|peer| peer.name.chars().count())
                .max()
                .unwrap_or(0);
            for peer in &self.peers {
                let connection = match (peer.connected, peer.round_trip_ms, &peer.problem) {
                    (true, Some(ms), _) => format!("connected, round trip {ms:.1} ms"),
                    (true, None, _) => "connected".to_owned(),
                    (false, _, Some(problem)) => format!("not connected: {problem}"),
                    (false, _, None) => "not connected".to_owned(),
                };
                writeln!(
                    f,
                    "  {:<width$}  beyond the {:<6}  {connection}",
                    peer.name,
                    format!("{} edge", peer.edge)
                )?;
            }
        }
        if !self.nearby.is_empty() {
            writeln!(f, "Nearby:")?;
        }
        for machine in &self.nearby {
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
            // Loopback and the like say nothing; a few addresses are enough to recognise it.
            let addresses: Vec<&String> = machine
                .addresses
                .iter()
                .filter(|address| !address.starts_with("127."))
                .collect();
            let at = match addresses.as_slice() {
                [] => String::new(),
                shown @ [_, _, _, _, ..] => format!(
                    " at {}, {}, {} and {} more",
                    shown[0],
                    shown[1],
                    shown[2],
                    shown.len() - 3
                ),
                shown => format!(
                    " at {}",
                    shown
                        .iter()
                        .map(|address| address.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            writeln!(
                f,
                "  {} ({}){at}{notes}",
                machine.name,
                os_name(&machine.os)
            )?;
        }
        if !self.discovery {
            writeln!(
                f,
                "Network:  discovery is off in the settings: peers need addresses"
            )?;
        }
        for network in &self.networks {
            if network.public {
                writeln!(
                    f,
                    "Network:  {} is public: mkc keeps quiet there, and Windows lets nothing in",
                    network.name
                )?;
            }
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
        if !self.privileged {
            writeln!(
                f,
                "Access:   pairing here takes an administrator, as mkc runs as a Windows service"
            )?;
        }
        if let Some(log) = &self.log {
            writeln!(f, "Log:      {log}")?;
        }
        Ok(())
    }
}

/// An OS as people name it.
pub fn os_name(os: &str) -> &str {
    match os {
        "windows" => "Windows",
        "linux" => "Linux",
        "macos" => "macOS",
        "" => "unknown OS",
        other => other,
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

/// The tray's picture and tooltip for the agent's state. `release` is how to bring the
/// pointer back, shown while it is away.
pub fn summary(pointer: &Pointer, peers: &[PeerState], release: &str) -> (Tone, String) {
    match pointer {
        Pointer::Away { peer } if release.is_empty() => {
            (Tone::Away, format!("The pointer is on {peer}"))
        }
        Pointer::Away { peer } => (
            Tone::Away,
            format!("The pointer is on {peer}: hold {release} to bring it back"),
        ),
        Pointer::Visiting { peer } => (Tone::Away, format!("Controlled from {peer}")),
        Pointer::Here => {
            let connected: Vec<&str> = peers
                .iter()
                .filter(|peer| peer.connected)
                .map(|peer| peer.name.as_str())
                .collect();
            if peers.is_empty() {
                (
                    Tone::Alone,
                    "No machine paired yet: open Settings to pair one".to_owned(),
                )
            } else if connected.is_empty() {
                (
                    Tone::Alone,
                    "Waiting for paired machines to connect".to_owned(),
                )
            } else {
                (
                    Tone::Connected,
                    format!("Connected to {}", connected.join(", ")),
                )
            }
        }
    }
}

/// The tray's picture and tooltip while mkc does not work.
pub fn stopped_summary(stopped: &Stopped) -> (Tone, String) {
    let next = match stopped.retry_in_s {
        Some(_) => "mkc tries again shortly",
        None => "open Settings to try again",
    };
    (
        Tone::Problem,
        format!("mkc stopped working: {}. {next}", stopped.reason),
    )
}

#[cfg(test)]
mod tests {
    use mkc_core::tray::Tone;

    use super::{Status, Stopped, duration, keys_in_words, stopped_summary, summary};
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
            problem: None,
        }
    }

    #[test]
    fn the_tray_tells_the_state_at_a_glance() {
        assert_eq!(summary(&Pointer::Here, &[], "").0, Tone::Alone);
        assert_eq!(
            summary(&Pointer::Here, &[peer("laptop", false)], ""),
            (Tone::Alone, "Waiting for paired machines to connect".into())
        );
        assert_eq!(
            summary(
                &Pointer::Here,
                &[peer("laptop", true), peer("tv", false)],
                ""
            ),
            (Tone::Connected, "Connected to laptop".into())
        );
        assert_eq!(
            summary(
                &Pointer::Away {
                    peer: "laptop".into()
                },
                &[peer("laptop", true)],
                "left Ctrl+Shift+Alt+Win"
            ),
            (
                Tone::Away,
                "The pointer is on laptop: hold left Ctrl+Shift+Alt+Win to bring it back".into()
            )
        );
        let (tone, text) = stopped_summary(&Stopped {
            reason: "the desktop refused remote control".into(),
            retry_in_s: None,
        });
        assert_eq!(tone, Tone::Problem);
        assert!(text.ends_with("open Settings to try again"), "{text}");
    }

    #[test]
    fn key_combinations_read_as_people_write_them() {
        let codes = |names: &[&str]| {
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
        };
        let meta = if cfg!(windows) { "Win" } else { "Super" };
        assert_eq!(
            keys_in_words(&codes(&["ControlLeft", "ShiftLeft", "AltLeft", "MetaLeft"])),
            format!("left Ctrl+Shift+Alt+{meta}")
        );
        assert_eq!(
            keys_in_words(&codes(&["ControlRight", "KeyQ"])),
            "Right Ctrl+Q"
        );
        assert_eq!(keys_in_words(&codes(&["ScrollLock"])), "ScrollLock");
    }

    #[test]
    fn status_reads_well_and_survives_json() {
        let mut status = Status {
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
            stopped: None,
            problems: vec!["this machine cannot send its pointer to others".into()],
            receive_only: false,
            release_keys: vec!["ControlLeft".into(), "Escape".into()],
            discovery: true,
            networks: Vec::new(),
            privileged: true,
            raise: 0,
            locked: false,
            corner: 0,
            delay_ms: 0,
            lock_together: false,
            aligns: Vec::new(),
            hotkeys: crate::config::HotkeysConfig::default(),
            peer_hotkeys: Vec::new(),
        };
        let text = status.to_string();
        assert!(
            text.starts_with("mkc 0.1.0 on \"desk\", running for 2 h 13 min\n"),
            "{text}"
        );
        assert!(
            text.contains("Problem:  this machine cannot send its pointer to others\n"),
            "{text}"
        );
        assert!(
            text.contains("Pointer:  here, controlled from laptop\n"),
            "{text}"
        );
        assert!(
            text.contains("  laptop  beyond the right edge  connected, round trip 0.8 ms\n"),
            "{text}"
        );
        assert!(
            text.contains("  tv      beyond the right edge  not connected\n"),
            "{text}"
        );
        assert!(text.contains("Return:   hold Left Ctrl+Escape"), "{text}");
        assert!(
            text.contains("Clipboard: shared, copies up to 32 MB\n"),
            "{text}"
        );
        assert!(text.contains("Runs as:  the Windows service"), "{text}");
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(serde_json::from_str::<Status>(&json).unwrap(), status);
        assert_eq!(duration(59), "59 s");
        assert_eq!(duration(61), "1 min");

        // While mkc waits to try again, that comes first, and nothing claims where the pointer is.
        status.stopped = Some(Stopped {
            reason: "the desktop ended mkc's session".into(),
            retry_in_s: Some(30),
        });
        let text = status.to_string();
        assert!(
            text.contains("Problem:  the desktop ended mkc's session. mkc tries again in 30 s"),
            "{text}"
        );
        assert!(!text.contains("Pointer:"), "{text}");
    }
}

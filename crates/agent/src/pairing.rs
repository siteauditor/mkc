//! Pairing as the agent runs it: showing a code for another machine to type, or typing the code
//! another machine shows, then trusting each other's keys. [`mkc_net::pairing`] holds the
//! protocol; this module keeps the state `mkc pair` asks about, and writes the settings.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use mkc_core::layout::Edge;
use mkc_net::{Check, Fingerprint, Nearby, Paired, PairingCode};
use mkc_proto::pairing::About;
use serde::{Deserialize, Serialize};

use crate::config::{Config, edge_name};

/// How long a pairing code works.
pub const OPEN_FOR: Duration = Duration::from_secs(5 * 60);

/// How pairing goes, as `mkc pair` sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum PairState {
    /// No code is shown.
    Idle,
    /// `code` is shown, for this many more seconds.
    Waiting { seconds_left: u64, code: String },
    /// A machine paired. It goes by `name` here, beyond `edge`.
    Paired {
        name: String,
        os: String,
        edge: String,
    },
    /// The last attempt failed, which spent the code.
    Failed { reason: String },
    /// The code expired unused.
    Expired,
}

impl PairState {
    /// The state as a client sees it: one that may not pair does not see the code, which would
    /// let it pair a machine of its choosing.
    pub fn seen_by(self, privileged: bool) -> Self {
        match self {
            Self::Waiting { seconds_left, .. } if !privileged => Self::Waiting {
                seconds_left,
                code: String::new(),
            },
            state => state,
        }
    }
}

/// A machine running mkc on the local network, as `mkc pair` and `mkc status` list it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NearbyMachine {
    pub name: String,
    pub os: String,
    pub fingerprint: String,
    pub addresses: Vec<String>,
    /// Whether it shows a pairing code.
    pub pairing: bool,
    /// The name it goes by here, if paired.
    pub paired_as: Option<String>,
}

impl NearbyMachine {
    pub fn new(nearby: &Nearby, config: &Config) -> Self {
        Self {
            name: nearby.name.clone(),
            os: nearby.os.clone(),
            fingerprint: nearby.fingerprint.to_string(),
            addresses: nearby.addresses.iter().map(ToString::to_string).collect(),
            pairing: nearby.pairing,
            paired_as: config
                .peer_with(&nearby.fingerprint)
                .map(|peer| peer.name.clone()),
        }
    }
}

/// The agent's pairing state. It outlives a session, since each pairing ends with a restart.
#[derive(Debug, Default)]
pub struct Pairing {
    /// The code shown, and until when.
    pub open: Option<(PairingCode, Instant)>,
    /// How the last pairing ended.
    pub last: Option<PairState>,
}

impl Pairing {
    pub fn state(&self, now: Instant) -> PairState {
        match (&self.open, &self.last) {
            (Some((code, until)), _) => PairState::Waiting {
                seconds_left: until.saturating_duration_since(now).as_secs(),
                code: code.to_string(),
            },
            (None, Some(last)) => last.clone(),
            (None, None) => PairState::Idle,
        }
    }

    /// Ends the code shown, if any, noting how.
    pub fn close(&mut self, how: PairState) {
        if self.open.take().is_some() {
            self.last = Some(how);
        }
    }
}

/// How this machine describes itself to the machine it pairs with.
pub fn about(config: &Config, edge: Option<Edge>) -> About {
    About {
        name: config.name.clone(),
        os: std::env::consts::OS.into(),
        edge,
    }
}

/// The decision on a device that proved it knows the code: whether the settings can take it.
pub fn check(config: &Config) -> Check {
    let config = config.clone();
    Box::new(move |fingerprint: &Fingerprint, about: &About| {
        let edge = about
            .edge
            .ok_or_else(|| "it did not say where it sits".to_owned())?;
        config
            .clone()
            .add_paired(&about.name, *fingerprint, edge, None)
            .map(|_| ())
            .map_err(|err| format!("{err:#}"))
    })
}

/// What remembering a pairing did.
#[derive(Debug)]
pub struct Remembered {
    /// The state to report, with the name the device goes by here.
    pub state: PairState,
    /// Whether the settings changed, which a running agent must start over to apply. Pairing
    /// again with a machine already paired the same way changes nothing.
    pub changed: bool,
}

/// Writes a pairing into the settings at `path`: the device `paired` describes, beyond `edge`.
pub fn remember(
    path: &Path,
    paired: &Paired,
    edge: Edge,
    address: Option<String>,
) -> Result<Remembered> {
    let before = Config::load_or_new(path)?;
    let mut config = before.clone();
    let name = config.add_paired(&paired.about.name, paired.peer, edge, address)?;
    let changed = config != before;
    if changed {
        config.save(path)?;
    }
    Ok(Remembered {
        state: PairState::Paired {
            name,
            os: paired.about.os.clone(),
            edge: edge_name(edge).to_owned(),
        },
        changed,
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use mkc_core::layout::Edge;
    use mkc_net::{Identity, Paired, PairingCode};
    use mkc_proto::pairing::About;

    use super::{PairState, Pairing, about, check, remember};
    use crate::config::Config;

    #[test]
    fn only_a_privileged_client_sees_the_code() {
        let waiting = PairState::Waiting {
            seconds_left: 30,
            code: "123 456".into(),
        };
        assert_eq!(waiting.clone().seen_by(true), waiting);
        assert_eq!(
            waiting.seen_by(false),
            PairState::Waiting {
                seconds_left: 30,
                code: String::new()
            }
        );
        assert_eq!(PairState::Expired.seen_by(false), PairState::Expired);
    }

    #[test]
    fn pairing_again_the_same_way_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("mkc-remember-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        let paired = Paired {
            peer: Identity::generate().unwrap().fingerprint(),
            about: About {
                name: "laptop".into(),
                os: "windows".into(),
                edge: Some(Edge::Left),
            },
            address: "192.168.1.20:24802".parse().unwrap(),
        };
        let address = || Some("192.168.1.20:24802".to_owned());
        let first = remember(&path, &paired, Edge::Right, address()).unwrap();
        assert!(first.changed);
        let again = remember(&path, &paired, Edge::Right, address()).unwrap();
        assert!(!again.changed, "nothing to start over for");
        assert_eq!(again.state, first.state);
        // Moving the machine to another edge does change the settings.
        assert!(remember(&path, &paired, Edge::Top, None).unwrap().changed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_state_counts_down_then_reports_how_it_ended() {
        let now = Instant::now();
        let mut pairing = Pairing::default();
        assert_eq!(pairing.state(now), PairState::Idle);
        let code: PairingCode = "482913".parse().unwrap();
        pairing.open = Some((code, now + Duration::from_secs(90)));
        assert_eq!(
            pairing.state(now),
            PairState::Waiting {
                seconds_left: 90,
                code: "482 913".into()
            }
        );
        pairing.close(PairState::Expired);
        assert_eq!(pairing.state(now), PairState::Expired);
        // Closing again, with nothing shown, keeps the outcome.
        pairing.close(PairState::Idle);
        assert_eq!(pairing.state(now), PairState::Expired);
    }

    #[test]
    fn the_shower_refuses_a_device_it_has_no_room_for() {
        let mut config = Config::new("desk".into());
        let laptop = Identity::generate().unwrap().fingerprint();
        config
            .add_paired("laptop", laptop, Edge::Left, None)
            .unwrap();
        let check = check(&config);
        let tablet = Identity::generate().unwrap().fingerprint();
        let wants = |edge| about(&Config::new("tablet".into()), edge);
        assert!(check(&tablet, &wants(Some(Edge::Right))).is_ok());
        let taken = check(&tablet, &wants(Some(Edge::Left))).unwrap_err();
        assert!(taken.contains("left"), "{taken}");
        assert!(check(&tablet, &wants(None)).is_err());
        // The machine already paired may move to another edge.
        assert!(check(&laptop, &wants(Some(Edge::Top))).is_ok());
    }
}

//! The agent's settings: this machine's name and port, the keys that bring the pointer back, and
//! its peers. They live in a TOML file, which pairing, the settings window and the `mkc`
//! commands write, and which a running mkc applies when it changes through them or
//! `mkc reload`.
//!
//! v0.1 keeps peers' fingerprints in the same file. Once the agent becomes the file's only
//! writer, trusted keys move to a store of their own.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use mkc_core::layout::Edge;
use mkc_net::Fingerprint;
use mkc_proto::HidUsage;
use serde::{Deserialize, Serialize};

use crate::engine::{ClipboardSettings, Peer};

/// The UDP port mkc listens on unless the file says otherwise.
pub const DEFAULT_PORT: u16 = 24802;

/// The largest copy, in MB, that mkc sends or fetches unless the file says otherwise.
pub const DEFAULT_CLIPBOARD_MB: u32 = 32;
/// The largest the file may set: the protocol's own limit.
pub const MAX_CLIPBOARD_MB: u32 = (mkc_proto::message::limits::CLIPBOARD_BYTES >> 20) as u32;

/// Left Ctrl, Shift, Alt and Meta, held together, bring the pointer back.
pub const DEFAULT_RELEASE_KEYS: [&str; 4] = ["ControlLeft", "ShiftLeft", "AltLeft", "MetaLeft"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// How this machine introduces itself to its peers.
    pub name: String,
    /// The UDP port to listen on.
    #[serde(default = "default_port")]
    pub port: u16,
    /// W3C `code` names of the keys that, held together while the pointer is on another
    /// machine, bring it back.
    #[serde(default = "default_release_keys")]
    pub release_keys: Vec<String>,
    /// Whether mkc announces this machine on the local network and looks for others there, by
    /// multicast DNS. Without it, peers need addresses, and pairing needs `--address`.
    #[serde(default = "yes")]
    pub discovery: bool,
    /// Sharing the clipboard with the peers.
    #[serde(default)]
    pub clipboard: ClipboardConfig,
    /// How the pointer crosses to other machines.
    #[serde(default, skip_serializing_if = "SwitchingConfig::is_default")]
    pub switching: SwitchingConfig,
    /// Key combinations that act from anywhere.
    #[serde(default, skip_serializing_if = "HotkeysConfig::is_default")]
    pub hotkeys: HotkeysConfig,
    #[serde(default, rename = "peer", skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<PeerEntry>,
}

/// How the pointer crosses to other machines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchingConfig {
    /// Pixels at each end of an edge that never cross, so the corners stay reachable: a
    /// window's close button, or the desktop's hot corner. 0 crosses everywhere.
    #[serde(default)]
    pub corner: u32,
    /// How long, in milliseconds, the pointer must push against an edge before it crosses.
    /// 0 crosses at once.
    #[serde(default)]
    pub delay_ms: u32,
    /// Lock this machine's screen when a paired machine locks its own.
    #[serde(default)]
    pub lock_together: bool,
}

impl SwitchingConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Key combinations that act from anywhere, each as W3C key codes held together; empty for
/// none. A machine's own hotkey, which sends the pointer there, is its `hotkey`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HotkeysConfig {
    /// Keeps the pointer on this machine, or lets it cross again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lock: Vec<String>,
    /// Sends the pointer to the next paired machine, and from the last one back here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next: Vec<String>,
}

impl HotkeysConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Key codes as HID usages, or why one is not a key.
pub fn usages(codes: &[String]) -> Result<Vec<HidUsage>> {
    codes
        .iter()
        .map(|code| {
            HidUsage::from_code(code).ok_or_else(|| {
                anyhow!(
                    "{code:?} is not a key mkc knows: name keys as ControlLeft, ShiftRight, KeyA \
                     or F12"
                )
            })
        })
        .collect()
}

/// How a peer's screen lines up with this machine's along the edge between them, when they
/// differ in size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Align {
    /// Each end meets each end: the pointer keeps its share of the way along.
    #[default]
    Stretch,
    /// The top or left ends meet: the pointer keeps its distance from them.
    Start,
    /// The middles meet.
    Center,
    /// The bottom or right ends meet.
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardConfig {
    /// Whether this machine offers what is copied here to its peers, and takes their copies.
    #[serde(default = "yes")]
    pub share: bool,
    /// The largest copy, in MB, this machine sends or fetches.
    #[serde(default = "default_clipboard_mb")]
    pub max_mb: u32,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            share: true,
            max_mb: DEFAULT_CLIPBOARD_MB,
        }
    }
}

impl ClipboardConfig {
    /// The settings as the engine uses them.
    pub fn settings(&self) -> ClipboardSettings {
        ClipboardSettings {
            share: self.share,
            max_bytes: usize::try_from(self.max_mb).unwrap_or(0) << 20,
        }
    }
}

fn yes() -> bool {
    true
}

fn default_clipboard_mb() -> u32 {
    DEFAULT_CLIPBOARD_MB
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerEntry {
    pub name: String,
    /// The peer's key, as its `mkc id` prints it.
    pub fingerprint: String,
    /// The edge of this machine's desktop the peer sits beyond: left, right, top or bottom.
    pub edge: String,
    /// Where to reach the peer, as `host:port`. Without it, mkc waits for the peer to connect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// How its screen lines up with this machine's along the edge between them.
    #[serde(default, skip_serializing_if = "is_stretch")]
    pub align: Align,
    /// Keys that, held together, send the pointer to this peer from anywhere.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hotkey: Vec<String>,
    /// Where the peer was last reached, as `ip:port`, which is tried until discovery finds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen_at: Option<String>,
    /// When the user last placed the peer beyond its edge, in seconds since the Unix epoch:
    /// the peer's own placement of this machine yields to a newer one, and wins over an older.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub placed: u64,
}

fn is_stretch(align: &Align) -> bool {
    *align == Align::Stretch
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Seconds since the Unix epoch, now.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_release_keys() -> Vec<String> {
    DEFAULT_RELEASE_KEYS.map(String::from).to_vec()
}

impl Config {
    pub fn new(name: String) -> Self {
        Self {
            name,
            port: DEFAULT_PORT,
            release_keys: default_release_keys(),
            discovery: true,
            clipboard: ClipboardConfig::default(),
            switching: SwitchingConfig::default(),
            hotkeys: HotkeysConfig::default(),
            peers: Vec::new(),
        }
    }

    /// The settings stored at `path`, or `None` if there is no file yet.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let config: Self = toml::from_str(&text).map_err(|err| {
            // TOML's own message names the line and shows it; the field type names it gives
            // ("u16") are a programmer's.
            let message = err
                .to_string()
                .replace("expected u16", "expected a number from 1 to 65535")
                .replace("expected u32", "expected a whole number");
            anyhow!(
                "the settings file {} has a mistake: {}",
                path.display(),
                message.trim_end()
            )
        })?;
        config
            .validate()
            .with_context(|| format!("the settings file {} has a mistake", path.display()))?;
        Ok(Some(config))
    }

    /// The settings at `path`, or fresh ones named after this host.
    pub fn load_or_new(path: &Path) -> Result<Self> {
        Ok(Self::load(path)?.unwrap_or_else(|| Self::new(host_name())))
    }

    /// Writes the settings to `path`, replacing the file in one step, readable by this user
    /// only.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let body = toml::to_string_pretty(self).context("writing the settings as TOML")?;
        let text = format!(
            "# mkc's settings. Pairing, the settings window and the `mkc` commands change this\n\
             # file; after changing it by hand, `mkc reload` applies it.\n\n{body}"
        );
        // The settings say whom to trust, so only this user may change them.
        mkc_core::files::write_private(path, text.as_bytes())
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Checks everything a running agent relies on.
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.name.trim().is_empty(), "the machine needs a name");
        ensure!(
            self.name.len() <= mkc_proto::message::limits::NAME_BYTES,
            "the machine name is longer than {} bytes",
            mkc_proto::message::limits::NAME_BYTES
        );
        self.release_keys()?;
        usages(&self.hotkeys.lock).context("the lock hotkey")?;
        usages(&self.hotkeys.next).context("the next-machine hotkey")?;
        // Each hotkey does one thing.
        let mut chords: Vec<Vec<String>> = Vec::new();
        for chord in [&self.hotkeys.lock, &self.hotkeys.next]
            .into_iter()
            .chain(self.peers.iter().map(|peer| &peer.hotkey))
            .filter(|chord| !chord.is_empty())
        {
            let mut sorted = chord.clone();
            sorted.sort();
            ensure!(
                !chords.contains(&sorted),
                "two hotkeys are both {}: give each its own keys",
                chord.join("+")
            );
            chords.push(sorted);
        }
        ensure!(
            self.switching.corner <= 500,
            "corners of up to 500 pixels can be kept from crossing, not {}",
            self.switching.corner
        );
        ensure!(
            self.switching.delay_ms <= 2000,
            "the pointer can be made to wait up to 2000 ms at an edge, not {}",
            self.switching.delay_ms
        );
        ensure!(
            (1..=MAX_CLIPBOARD_MB).contains(&self.clipboard.max_mb),
            "the largest clipboard copy must be from 1 to {MAX_CLIPBOARD_MB} MB, not {}",
            self.clipboard.max_mb
        );
        for (index, peer) in self.peers.iter().enumerate() {
            let checked = peer.check()?;
            for other in &self.peers[..index] {
                ensure!(other.name != peer.name, "two peers are named {}", peer.name);
                let other = other.check()?;
                ensure!(
                    other.fingerprint != checked.fingerprint,
                    "{} and {} have the same fingerprint",
                    other.name,
                    peer.name
                );
                ensure!(
                    other.edge != checked.edge,
                    "{} is already beyond the {} edge, where {} would go: pick another edge, or \
                     forget {} first",
                    other.name,
                    edge_name(checked.edge),
                    peer.name,
                    other.name
                );
            }
        }
        Ok(())
    }

    /// The peers, as the engine knows them.
    pub fn engine_peers(&self) -> Result<Vec<Peer>> {
        self.peers.iter().map(PeerEntry::check).collect()
    }

    /// The release keys, as HID usages.
    pub fn release_keys(&self) -> Result<Vec<HidUsage>> {
        ensure!(
            !self.release_keys.is_empty(),
            "release_keys must name at least one key"
        );
        self.release_keys
            .iter()
            .map(|code| {
                HidUsage::from_code(code).ok_or_else(|| {
                    anyhow!(
                        "{code:?} is not a key mkc knows: name keys as ControlLeft, ShiftRight, \
                         KeyA or F12"
                    )
                })
            })
            .collect()
    }

    /// Adds a peer, or replaces the one with the same name. On error, nothing changes.
    pub fn set_peer(&mut self, mut peer: PeerEntry) -> Result<()> {
        peer.check()?;
        if peer.placed == 0 {
            peer.placed = unix_now();
        }
        let mut updated = self.clone();
        updated.peers.retain(|existing| existing.name != peer.name);
        updated.peers.push(peer);
        updated.validate()?;
        *self = updated;
        Ok(())
    }

    /// Removes the peer named `name`; false if there was none.
    pub fn remove_peer(&mut self, name: &str) -> bool {
        let before = self.peers.len();
        self.peers.retain(|peer| peer.name != name);
        self.peers.len() != before
    }

    /// Moves the peer `name` beyond `edge`. A peer already beyond `edge` takes `name`'s old
    /// edge, so two machines swap places. On error, nothing changes.
    pub fn move_peer(&mut self, name: &str, edge: Edge) -> Result<()> {
        self.move_peer_since(name, edge, unix_now())
    }

    /// As [`Self::move_peer`], for a placement made at `since`, as the peer's own user may have
    /// made it. A peer moved out of the way is placed now.
    pub fn move_peer_since(&mut self, name: &str, edge: Edge, since: u64) -> Result<()> {
        let mut updated = self.clone();
        let moving = updated
            .peers
            .iter()
            .position(|peer| peer.name.eq_ignore_ascii_case(name))
            .with_context(|| format!("no paired machine is named {name}"))?;
        let old = updated.peers[moving].edge.clone();
        for (index, peer) in updated.peers.iter_mut().enumerate() {
            if index != moving && parse_edge(&peer.edge).is_ok_and(|taken| taken == edge) {
                peer.edge.clone_from(&old);
                peer.placed = unix_now();
            }
        }
        updated.peers[moving].edge = edge_name(edge).to_owned();
        updated.peers[moving].placed = since;
        updated.validate()?;
        *self = updated;
        Ok(())
    }

    /// The peer with this key, if any.
    pub fn peer_with(&self, fingerprint: &Fingerprint) -> Option<&PeerEntry> {
        self.peers.iter().find(|peer| {
            peer.fingerprint
                .parse::<Fingerprint>()
                .is_ok_and(|known| known == *fingerprint)
        })
    }

    /// Trusts a device that just paired, beyond `edge`, and returns the name it goes by here.
    /// A device paired before keeps its name here and moves to `edge`. A new one takes the name
    /// it gave, with a number added if another peer has it. On error, nothing changes.
    pub fn add_paired(
        &mut self,
        name: &str,
        fingerprint: Fingerprint,
        edge: Edge,
        address: Option<String>,
    ) -> Result<String> {
        let mut updated = self.clone();
        let known = updated.peers.iter_mut().find(|peer| {
            peer.fingerprint
                .parse::<Fingerprint>()
                .is_ok_and(|known| known == fingerprint)
        });
        let name = match known {
            Some(peer) => {
                // The same place again is no new placement.
                if parse_edge(&peer.edge).ok() != Some(edge) {
                    peer.edge = edge_name(edge).to_owned();
                    peer.placed = unix_now();
                }
                if address.is_some() {
                    peer.address = address;
                }
                peer.name.clone()
            }
            None => {
                let given: String = name.chars().filter(|c| !c.is_control()).collect();
                let base = match given.trim() {
                    "" => "peer",
                    trimmed => trimmed,
                };
                let mut unique = base.to_owned();
                for number in 2.. {
                    if !updated.peers.iter().any(|peer| peer.name == unique) {
                        break;
                    }
                    unique = format!("{base}-{number}");
                }
                updated.peers.push(PeerEntry {
                    name: unique.clone(),
                    fingerprint: fingerprint.to_string(),
                    edge: edge_name(edge).to_owned(),
                    address,
                    placed: unix_now(),
                    seen_at: None,
                    align: Default::default(),
                    hotkey: Vec::new(),
                });
                unique
            }
        };
        updated.validate()?;
        *self = updated;
        Ok(name)
    }
}

impl PeerEntry {
    fn check(&self) -> Result<Peer> {
        ensure!(!self.name.trim().is_empty(), "a peer needs a name");
        let fingerprint: Fingerprint = self
            .fingerprint
            .parse()
            .with_context(|| format!("the fingerprint of {}", self.name))?;
        let edge = parse_edge(&self.edge).with_context(|| format!("the edge of {}", self.name))?;
        usages(&self.hotkey).with_context(|| format!("the hotkey of {}", self.name))?;
        if let Some(address) = &self.address {
            // A host alone means mkc's usual port.
            let address = with_port(address);
            ensure!(
                address.rsplit_once(':').is_some_and(|(host, port)| {
                    !host.is_empty() && port.parse::<u16>().is_ok()
                }),
                "the address of {} is {address:?}: give a host name or IP address, with :port \
                 if not {DEFAULT_PORT}",
                self.name
            );
        }
        Ok(Peer {
            name: self.name.clone(),
            fingerprint,
            edge,
            since: self.placed,
            align: self.align,
        })
    }
}

/// An edge from its name in the settings.
pub fn parse_edge(text: &str) -> Result<Edge> {
    Ok(match text.trim().to_ascii_lowercase().as_str() {
        "left" => Edge::Left,
        "right" => Edge::Right,
        "top" => Edge::Top,
        "bottom" => Edge::Bottom,
        _ => bail!("{text:?} is not an edge: left, right, top or bottom"),
    })
}

pub fn edge_name(edge: Edge) -> &'static str {
    match edge {
        Edge::Left => "left",
        Edge::Right => "right",
        Edge::Top => "top",
        Edge::Bottom => "bottom",
    }
}

/// Adds the default port to an address without one.
pub fn with_port(address: &str) -> String {
    let has_port = address
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
    if has_port {
        address.to_owned()
    } else {
        format!("{address}:{DEFAULT_PORT}")
    }
}

/// Where mkc keeps its files.
#[derive(Debug, Clone)]
pub struct Paths {
    /// The settings, `config.toml`.
    pub config: PathBuf,
    /// The device key, readable by this user only.
    pub key: PathBuf,
    /// The background agent's log.
    pub log: PathBuf,
}

impl Paths {
    /// `$XDG_CONFIG_HOME/mkc` and `$XDG_STATE_HOME/mkc` on Linux; `%APPDATA%\mkc` and
    /// `%LOCALAPPDATA%\mkc` on Windows.
    pub fn locate() -> Result<Self> {
        let (config, state) = if cfg!(windows) {
            (env_dir("APPDATA", None)?, env_dir("LOCALAPPDATA", None)?)
        } else {
            (
                env_dir("XDG_CONFIG_HOME", Some(".config"))?,
                env_dir("XDG_STATE_HOME", Some(".local/state"))?,
            )
        };
        Ok(Self {
            config: config.join("mkc").join("config.toml"),
            key: state.join("mkc").join("device-key.der"),
            log: state.join("mkc").join("agent.log"),
        })
    }

    /// Where mkc run by its Windows service keeps its files: `%ProgramData%\mkc`, which only the
    /// system account and administrators may read or change.
    pub fn system() -> Result<Self> {
        // Asked of Windows: an elevated installer must not take this from the environment,
        // which the user who started it controls.
        #[cfg(windows)]
        let dir = mkc_platform_windows::folders::program_data()?.join("mkc");
        #[cfg(not(windows))]
        let dir = env_dir("ProgramData", None)?.join("mkc");
        Ok(Self {
            config: dir.join("config.toml"),
            key: dir.join("device-key.der"),
            log: dir.join("agent.log"),
        })
    }

    /// The files the running mkc uses: the service's when it is installed, else this user's.
    pub fn current() -> Result<Self> {
        #[cfg(windows)]
        if mkc_platform_windows::service::installed() {
            return Self::system();
        }
        Self::locate()
    }
}

/// The directory a variable names, or `fallback` under the home directory when it is unset.
fn env_dir(variable: &str, fallback: Option<&str>) -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os(variable).filter(|dir| !dir.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let fallback = fallback.with_context(|| format!("%{variable}% is not set"))?;
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .context("$HOME is not set")?;
    Ok(PathBuf::from(home).join(fallback))
}

/// This machine's network name, for a fresh configuration.
pub fn host_name() -> String {
    let name = if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        fs::read_to_string("/proc/sys/kernel/hostname").ok()
    };
    name.map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "mkc".to_owned())
}

#[cfg(test)]
mod tests {
    use mkc_core::layout::Edge;
    use mkc_net::Fingerprint;

    use super::{Config, PeerEntry, with_port};

    #[test]
    fn moving_a_peer_onto_a_taken_edge_swaps_the_two() {
        let mut config = Config::new("desk".into());
        let laptop = Fingerprint::of_public_key(b"laptop");
        let tablet = Fingerprint::of_public_key(b"tablet");
        config
            .add_paired("laptop", laptop, Edge::Left, None)
            .unwrap();
        config
            .add_paired("tablet", tablet, Edge::Right, None)
            .unwrap();
        config.move_peer("laptop", Edge::Top).unwrap();
        assert_eq!(config.peers[0].edge, "top");
        config.move_peer("laptop", Edge::Right).unwrap();
        assert_eq!(
            (config.peers[0].edge.as_str(), config.peers[1].edge.as_str()),
            ("right", "top")
        );
        assert!(config.move_peer("nobody", Edge::Left).is_err());
    }

    #[test]
    fn paired_devices_get_unique_names_and_keep_theirs_when_paired_again() {
        let mut config = Config::new("desk".into());
        let laptop = Fingerprint::of_public_key(b"laptop");
        let other = Fingerprint::of_public_key(b"another laptop");
        let name = config
            .add_paired("laptop", laptop, Edge::Left, None)
            .unwrap();
        assert_eq!(name, "laptop");
        // Another device with the same name gets a number.
        let name = config
            .add_paired("laptop", other, Edge::Right, Some("10.0.0.2:24802".into()))
            .unwrap();
        assert_eq!(name, "laptop-2");
        assert_eq!(config.peers[1].address.as_deref(), Some("10.0.0.2:24802"));
        // The first device again: same name, new edge, nothing added.
        config.remove_peer("laptop-2");
        let name = config
            .add_paired("renamed", laptop, Edge::Bottom, None)
            .unwrap();
        assert_eq!((name.as_str(), config.peers.len()), ("laptop", 1));
        assert_eq!(config.peers[0].edge, "bottom");
        assert_eq!(config.peer_with(&laptop).unwrap().name, "laptop");
        // A taken edge refuses, and changes nothing.
        let before = config.clone();
        assert!(
            config
                .add_paired("tablet", other, Edge::Bottom, None)
                .is_err()
        );
        assert_eq!(config, before);
        // Control characters never reach the settings.
        let name = config
            .add_paired("ta\u{7}ble\nt", other, Edge::Top, None)
            .unwrap();
        assert_eq!(name, "tablet");
    }

    fn peer(name: &str, key: &[u8], edge: &str) -> PeerEntry {
        PeerEntry {
            name: name.into(),
            fingerprint: mkc_net::Fingerprint::of_public_key(key).to_string(),
            edge: edge.into(),
            address: Some("192.168.1.20:24802".into()),
            placed: 0,
            seen_at: None,
            align: Default::default(),
            hotkey: Vec::new(),
        }
    }

    #[test]
    fn settings_round_trip_through_toml() {
        let mut config = Config::new("desk".into());
        config.set_peer(peer("laptop", b"a", "right")).unwrap();
        let text = toml::to_string_pretty(&config).unwrap();
        assert!(text.contains("[[peer]]"), "{text}");
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed, config);
        // Defaults fill in what a hand-written file leaves out.
        let minimal: Config = toml::from_str("name = \"desk\"").unwrap();
        assert_eq!(minimal, Config::new("desk".into()));
        assert!(toml::from_str::<Config>("name = \"desk\"\ncolour = 1").is_err());
    }

    #[test]
    fn bad_settings_are_refused() {
        let mut config = Config::new("desk".into());
        assert!(config.set_peer(peer("laptop", b"a", "sideways")).is_err());
        let mut wrong_key = peer("laptop", b"a", "right");
        wrong_key.fingerprint = "SHA256:nope".into();
        assert!(config.set_peer(wrong_key).is_err());
        let mut no_host = peer("laptop", b"a", "right");
        no_host.address = Some(":24802".into());
        assert!(config.set_peer(no_host).is_err());
        // A host alone means mkc's usual port.
        let mut no_port = peer("laptop", b"a", "right");
        no_port.address = Some("192.168.1.20".into());
        let mut bare = config.clone();
        bare.set_peer(no_port).unwrap();

        config.set_peer(peer("laptop", b"a", "right")).unwrap();
        // One peer per edge.
        assert!(config.set_peer(peer("tablet", b"b", "Right")).is_err());
        // Re-adding a peer by name replaces it.
        config.set_peer(peer("laptop", b"c", "left")).unwrap();
        assert_eq!(config.peers.len(), 1);
        assert!(config.remove_peer("laptop"));
        assert!(!config.remove_peer("laptop"));

        config.release_keys = vec!["NoSuchKey".into()];
        assert!(config.validate().is_err());
    }

    #[test]
    fn addresses_get_the_default_port() {
        assert_eq!(with_port("192.168.1.20"), "192.168.1.20:24802");
        assert_eq!(with_port("desk.local:4000"), "desk.local:4000");
    }
}

//! Finding mkc on the local network with multicast DNS service discovery, so that paired machines
//! reach each other wherever the network puts them, and pairing can list who is ready.
//!
//! Each machine announces the service `_mkc._udp.local.` with its fingerprint, name and OS in TXT
//! records, and whether it shows a pairing code. Nothing announced is trusted: the TLS handshake,
//! pinned on fingerprints, or pairing's code decides whom mkc talks to. The instance and host
//! names come from the fingerprint, so two machines with the same name never clash.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result};
use mdns_sd::{IfKind, ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::sync::mpsc;

use crate::identity::Fingerprint;

/// The DNS-SD service type mkc announces and browses.
pub const SERVICE: &str = "_mkc._udp.local.";

/// The version of the TXT records below.
const TXT_VERSION: &str = "0";

/// What this machine announces.
#[derive(Debug, Clone)]
pub struct Advert {
    pub fingerprint: Fingerprint,
    pub name: String,
    pub os: String,
    /// mkc's UDP port.
    pub port: u16,
    /// Whether this machine shows a pairing code.
    pub pairing: bool,
}

/// A machine running mkc on the local network, as it announces itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nearby {
    pub fingerprint: Fingerprint,
    pub name: String,
    pub os: String,
    /// Its IPv4 addresses, with mkc's port: the only kind mkc listens on.
    pub addresses: Vec<SocketAddr>,
    /// Whether it shows a pairing code.
    pub pairing: bool,
}

/// News from the network.
#[derive(Debug, Clone)]
pub enum Sighting {
    /// A machine announced itself, or changed what it announces.
    Seen(Nearby),
    /// A machine withdrew its announcement.
    Gone(Fingerprint),
}

/// Announces this machine and watches for others until dropped.
pub struct Discovery {
    daemon: ServiceDaemon,
    advert: Mutex<Advert>,
    /// The addresses whose networks hear nothing from mkc.
    excluded: Mutex<Vec<IpAddr>>,
}

impl Discovery {
    /// Starts announcing `advert` and browsing; sightings of other machines arrive on the
    /// receiver.
    pub fn start(advert: Advert) -> Result<(Self, mpsc::UnboundedReceiver<Sighting>)> {
        let daemon = ServiceDaemon::new().context("starting multicast DNS")?;
        daemon
            .register(service(&advert)?)
            .context("announcing this machine")?;
        let browsing = daemon
            .browse(SERVICE)
            .context("looking for other machines")?;
        let (sightings, receiver) = mpsc::unbounded_channel();
        let me = advert.fingerprint;
        tokio::spawn(async move {
            // Removals name the instance only.
            let mut instances: HashMap<String, Fingerprint> = HashMap::new();
            while let Ok(event) = browsing.recv_async().await {
                let sighting = match event {
                    ServiceEvent::ServiceResolved(resolved) => match nearby(&resolved) {
                        Some(nearby) if nearby.fingerprint != me => {
                            instances.insert(resolved.fullname.clone(), nearby.fingerprint);
                            Sighting::Seen(nearby)
                        }
                        _ => continue,
                    },
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        match instances.remove(&fullname) {
                            Some(fingerprint) => Sighting::Gone(fingerprint),
                            None => continue,
                        }
                    }
                    _ => continue,
                };
                if sightings.send(sighting).is_err() {
                    break;
                }
            }
        });
        Ok((
            Self {
                daemon,
                advert: Mutex::new(advert),
                excluded: Mutex::default(),
            },
            receiver,
        ))
    }

    /// Announces this machine under a new name.
    pub fn set_name(&self, name: &str) -> Result<()> {
        let mut advert = self.advert.lock().unwrap_or_else(PoisonError::into_inner);
        if advert.name != name {
            name.clone_into(&mut advert.name);
            self.daemon
                .register(service(&advert)?)
                .context("announcing this machine")?;
        }
        Ok(())
    }

    /// Announces whether this machine shows a pairing code.
    pub fn set_pairing(&self, pairing: bool) -> Result<()> {
        let mut advert = self.advert.lock().unwrap_or_else(PoisonError::into_inner);
        if advert.pairing != pairing {
            advert.pairing = pairing;
            // Registering again re-announces the service with the new records.
            self.daemon
                .register(service(&advert)?)
                .context("announcing this machine")?;
        }
        Ok(())
    }
}

impl Discovery {
    /// Keeps mkc silent on the networks of `addresses`, such as public ones, where strangers
    /// would learn this machine's name and key; it neither announces nor listens there.
    pub fn exclude(&self, mut addresses: Vec<IpAddr>) -> Result<()> {
        addresses.sort();
        addresses.dedup();
        let mut excluded = self.excluded.lock().unwrap_or_else(PoisonError::into_inner);
        if *excluded == addresses {
            return Ok(());
        }
        let again: Vec<IfKind> = excluded
            .iter()
            .filter(|address| !addresses.contains(address))
            .map(|address| IfKind::Addr(*address))
            .collect();
        if !again.is_empty() {
            self.daemon
                .enable_interface(again)
                .context("announcing on a network again")?;
        }
        if !addresses.is_empty() {
            self.daemon
                .disable_interface(
                    addresses
                        .iter()
                        .map(|address| IfKind::Addr(*address))
                        .collect::<Vec<_>>(),
                )
                .context("keeping quiet on a network")?;
        }
        *excluded = addresses;
        Ok(())
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let fingerprint = self
            .advert
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fingerprint;
        let _ = self
            .daemon
            .unregister(&format!("{}.{SERVICE}", instance(&fingerprint)));
        let _ = self.daemon.shutdown();
    }
}

/// The instance name, and the host name before `.local.`: from the fingerprint, so unique.
fn instance(fingerprint: &Fingerprint) -> String {
    let hex: String = fingerprint.as_bytes()[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("mkc-{hex}")
}

fn service(advert: &Advert) -> Result<ServiceInfo> {
    let instance = instance(&advert.fingerprint);
    let fingerprint = advert.fingerprint.to_string();
    let properties = [
        ("v", TXT_VERSION),
        ("fp", fingerprint.as_str()),
        ("name", advert.name.as_str()),
        ("os", advert.os.as_str()),
        ("pair", if advert.pairing { "1" } else { "0" }),
    ];
    Ok(ServiceInfo::new(
        SERVICE,
        &instance,
        &format!("{instance}.local."),
        "",
        advert.port,
        &properties[..],
    )
    .context("describing this machine for multicast DNS")?
    // Announce every address the machine has, as its interfaces come and go.
    .enable_addr_auto())
}

/// What a resolved announcement says, if it is one mkc understands.
fn nearby(resolved: &ResolvedService) -> Option<Nearby> {
    if resolved.get_property_val_str("v")? != TXT_VERSION {
        return None;
    }
    let mut addresses: Vec<SocketAddr> = resolved
        .get_addresses_v4()
        .into_iter()
        .map(|ip| SocketAddr::new(IpAddr::V4(ip), resolved.get_port()))
        .collect();
    addresses.sort();
    Some(Nearby {
        fingerprint: resolved.get_property_val_str("fp")?.parse().ok()?,
        name: resolved.get_property_val_str("name")?.to_owned(),
        os: resolved.get_property_val_str("os").unwrap_or("").to_owned(),
        addresses,
        pairing: resolved.get_property_val_str("pair") == Some("1"),
    })
}

#[cfg(test)]
mod tests {
    use super::instance;
    use crate::Identity;

    #[test]
    fn instance_names_come_from_the_fingerprint() {
        let fingerprint = Identity::generate().unwrap().fingerprint();
        let name = instance(&fingerprint);
        assert!(name.starts_with("mkc-") && name.len() == 16);
        assert!(name[4..].chars().all(|c| c.is_ascii_hexdigit()));
    }
}

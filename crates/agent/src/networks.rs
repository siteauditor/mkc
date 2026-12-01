//! The networks this machine is on, checked every half minute: on Windows, whether the system
//! rates each one public, where mkc announces nothing and its firewall rule lets nothing in.

use std::net::IpAddr;
use std::time::Duration;

use tokio::sync::mpsc;

/// How often the networks are checked.
const EVERY: Duration = Duration::from_secs(30);

/// A network this machine is on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Network {
    /// The name the system shows for it.
    pub name: String,
    /// How the system rates it: public, private or domain.
    pub category: String,
    /// Whether strangers may be on it, by the system's rating.
    pub public: bool,
    /// This machine's addresses on it.
    pub addresses: Vec<IpAddr>,
}

/// The networks, each time they change. Where the system rates no networks, nothing arrives.
pub fn watch() -> mpsc::UnboundedReceiver<Vec<Network>> {
    let (sender, receiver) = mpsc::unbounded_channel();
    if cfg!(not(windows)) {
        // A closed channel: the session's loop never waits on it.
        return receiver;
    }
    tokio::spawn(async move {
        let mut last = None;
        loop {
            if let Ok(Some(networks)) = tokio::task::spawn_blocking(list).await
                && last.as_ref() != Some(&networks)
            {
                if sender.send(networks.clone()).is_err() {
                    return;
                }
                last = Some(networks);
            }
            tokio::time::sleep(EVERY).await;
            if sender.is_closed() {
                return;
            }
        }
    });
    receiver
}

#[cfg(windows)]
fn list() -> Option<Vec<Network>> {
    use mkc_platform_windows::network::{Category, connected};
    match connected() {
        Ok(networks) => Some(
            networks
                .into_iter()
                .map(|network| Network {
                    name: network.name,
                    category: network.category.name().to_owned(),
                    public: network.category == Category::Public,
                    addresses: network.addresses,
                })
                .collect(),
        ),
        Err(err) => {
            crate::log::log(format!("could not list the networks: {err:#}"));
            None
        }
    }
}

#[cfg(not(windows))]
fn list() -> Option<Vec<Network>> {
    None
}

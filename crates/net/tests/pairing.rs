//! Pairing between real QUIC endpoints on localhost.

use std::net::SocketAddr;
use std::time::Duration;

use mkc_net::{Check, Fingerprint, Identity, NetEvent, Network, Paired, PairingCode, Trust};
use mkc_proto::message::{Edge, Hello};
use mkc_proto::pairing::About;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(20);

struct Device {
    identity: Identity,
    network: Network,
    events: UnboundedReceiver<NetEvent>,
}

impl Device {
    fn start(name: &str, trusts: &[Fingerprint]) -> Self {
        let identity = Identity::generate().unwrap();
        let hello = Hello {
            protocol: 0,
            name: name.into(),
            os: "test".into(),
            version: "0.1.0".into(),
            capabilities: Vec::new(),
            monitors: Vec::new(),
        };
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (network, events) =
            Network::start(local, &identity, Trust::new(trusts.iter().copied()), hello).unwrap();
        Self {
            identity,
            network,
            events,
        }
    }

    fn address(&self) -> SocketAddr {
        self.network.local_addr().unwrap()
    }

    /// Shows `code`, accepting whatever `check` accepts.
    fn show(&self, code: &PairingCode, check: Check) {
        let about = About {
            name: "desk".into(),
            os: "linux".into(),
            edge: None,
        };
        self.network.open_pairing(code.clone(), about, check);
    }

    /// The next pairing event, skipping notices.
    async fn outcome(&mut self) -> Result<Paired, String> {
        loop {
            match timeout(WAIT, self.events.recv()).await {
                Ok(Some(NetEvent::Paired(paired))) => return Ok(paired),
                Ok(Some(NetEvent::PairingFailed(reason))) => return Err(reason),
                Ok(Some(_)) => {}
                Ok(None) => panic!("the network stopped"),
                Err(_) => panic!("no pairing outcome within {WAIT:?}"),
            }
        }
    }
}

fn accept_all() -> Check {
    Box::new(|_, _| Ok(()))
}

fn laptop_about() -> About {
    About {
        name: "laptop".into(),
        os: "windows".into(),
        // The laptop's user said the desk is on the laptop's right: so the laptop is on the
        // desk's left.
        edge: Some(Edge::Left),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_right_code_pairs_both_ways() {
    let mut desk = Device::start("desk", &[]);
    let laptop = Device::start("laptop", &[]);
    let code = PairingCode::random().unwrap();
    desk.show(&code, accept_all());

    let joined = laptop
        .network
        .pair(&[desk.address()], &code, &laptop_about())
        .await
        .unwrap();
    assert_eq!(joined.peer, desk.identity.fingerprint());
    assert_eq!(joined.about.name, "desk");
    assert_eq!(joined.address, desk.address());

    let shown = desk.outcome().await.unwrap();
    assert_eq!(shown.peer, laptop.identity.fingerprint());
    assert_eq!(shown.about, laptop_about());

    // The code is spent.
    let again = laptop
        .network
        .pair(&[desk.address()], &code, &laptop_about())
        .await;
    assert!(again.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_code_fails_and_spends_the_code() {
    let mut desk = Device::start("desk", &[]);
    let laptop = Device::start("laptop", &[]);
    let code: PairingCode = "123456".parse().unwrap();
    let wrong: PairingCode = "123457".parse().unwrap();
    desk.show(&code, accept_all());

    let err = laptop
        .network
        .pair(&[desk.address()], &wrong, &laptop_about())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("code was not right"), "{err:#}");
    let reason = desk.outcome().await.unwrap_err();
    assert!(reason.contains("wrong code"), "{reason}");

    // One guess per code: the right code no longer works either.
    assert!(
        laptop
            .network
            .pair(&[desk.address()], &code, &laptop_about())
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shower_may_refuse_and_says_why() {
    let mut desk = Device::start("desk", &[]);
    let laptop = Device::start("laptop", &[]);
    let code = PairingCode::random().unwrap();
    desk.show(&code, Box::new(|_, _| Err("no room on the left".into())));

    let err = laptop
        .network
        .pair(&[desk.address()], &code, &laptop_about())
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("desk refused the pairing: no room on the left"),
        "{err:#}"
    );
    assert!(desk.outcome().await.unwrap_err().contains("no room"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_key_gets_no_link_while_pairing_is_open() {
    let mut desk = Device::start("desk", &[]);
    // The stranger trusts the desk, but the desk does not trust it. Keeping the stranger keeps
    // its dial loop running.
    let stranger = Device::start("stranger", &[desk.identity.fingerprint()]);
    desk.show(&PairingCode::random().unwrap(), accept_all());
    stranger.network.keep_dialing(
        desk.identity.fingerprint(),
        Some(desk.address().to_string()),
    );
    // The open pairing admits the key to the handshake; the link still needs trust.
    let refused = loop {
        match timeout(WAIT, desk.events.recv()).await {
            Ok(Some(NetEvent::Notice(text))) if text.contains("not a paired device") => break text,
            Ok(Some(NetEvent::Up(link))) => panic!("a link came up with {}", link.peer()),
            Ok(Some(_)) => {}
            Ok(None) => panic!("the network stopped"),
            Err(_) => panic!("no refusal within {WAIT:?}"),
        }
    };
    assert!(refused.contains(&stranger.identity.fingerprint().to_string()));
}

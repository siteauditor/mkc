//! Links between real QUIC endpoints on localhost.

use std::net::SocketAddr;
use std::time::Duration;

use mkc_net::{Fingerprint, Identity, Link, NetEvent, Network, Trust};
use mkc_proto::message::{Capability, Hello};
use mkc_proto::{Message, Transfer};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

fn hello(name: &str) -> Hello {
    Hello {
        protocol: 0,
        name: name.into(),
        os: "test".into(),
        version: "0.1.0".into(),
        capabilities: vec![Capability::new("input", 0)],
        monitors: Vec::new(),
    }
}

struct Device {
    identity: Identity,
    network: Network,
    events: UnboundedReceiver<NetEvent>,
}

impl Device {
    fn start(name: &str, identity: Identity, trusts: &[Fingerprint]) -> Self {
        let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (network, events) = Network::start(
            local,
            &identity,
            Trust::new(trusts.iter().copied()),
            hello(name),
        )
        .unwrap();
        Self {
            identity,
            network,
            events,
        }
    }

    fn address(&self) -> String {
        self.network.local_addr().unwrap().to_string()
    }

    /// The next event other than a notice.
    async fn next(&mut self) -> NetEvent {
        loop {
            match timeout(WAIT, self.events.recv()).await {
                Ok(Some(NetEvent::Notice(_))) => {}
                Ok(Some(event)) => return event,
                Ok(None) => panic!("the network stopped"),
                Err(_) => panic!("no event within {WAIT:?}"),
            }
        }
    }

    async fn up(&mut self) -> Link {
        match self.next().await {
            NetEvent::Up(link) => link,
            other => panic!("expected a link, got {other:?}"),
        }
    }
}

fn pair() -> (Identity, Identity) {
    (Identity::generate().unwrap(), Identity::generate().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn paired_devices_exchange_hellos_messages_and_transfers() {
    let (a, b) = pair();
    let (fa, fb) = (a.fingerprint(), b.fingerprint());
    let mut desk = Device::start("desk", a, &[fb]);
    let mut laptop = Device::start("laptop", b, &[fa]);
    desk.network.keep_dialing(fb, Some(laptop.address()));

    let to_laptop = desk.up().await;
    let to_desk = laptop.up().await;
    assert_eq!(to_laptop.peer(), fb);
    assert_eq!(to_laptop.hello().name, "laptop");
    assert_eq!(to_desk.peer(), fa);
    assert_eq!(to_desk.hello().name, "desk");

    assert!(to_laptop.send(Message::Heartbeat { epoch: 4 }));
    match laptop.next().await {
        NetEvent::Message { peer, message, .. } => {
            assert_eq!(peer, fa);
            assert_eq!(message, Message::Heartbeat { epoch: 4 });
        }
        other => panic!("{other:?}"),
    }

    // A transfer larger than a control frame travels on its own stream.
    let text = "clipboard ".repeat(10_000);
    to_desk.send_transfer(Transfer::ClipboardText { text: text.clone() });
    match desk.next().await {
        NetEvent::Transfer { peer, transfer, .. } => {
            assert_eq!(peer, fb);
            assert_eq!(transfer, Transfer::ClipboardText { text });
        }
        other => panic!("{other:?}"),
    }

    // Closing one end takes the link down at the other.
    desk.network.close();
    match laptop.next().await {
        NetEvent::Down { peer, id, .. } => {
            assert_eq!(peer, fa);
            assert_eq!(id, to_desk.id());
        }
        other => panic!("{other:?}"),
    }
    assert!(desk.identity.fingerprint() != laptop.identity.fingerprint());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unpaired_device_is_refused_during_the_handshake() {
    let (a, b) = pair();
    let stranger_key = b.fingerprint();
    // The desk trusts nobody; the stranger trusts the desk.
    let mut desk = Device::start("desk", a, &[]);
    let mut stranger = Device::start("stranger", b, &[desk.identity.fingerprint()]);
    stranger
        .network
        .keep_dialing(desk.identity.fingerprint(), Some(desk.address()));

    // The desk only notes the refusal; it never reports a link or a message.
    let notice = match timeout(WAIT, desk.events.recv())
        .await
        .expect("the desk notes the refused handshake")
    {
        Some(NetEvent::Notice(text)) => text,
        Some(other) => panic!("the desk reported {other:?}"),
        None => panic!("the network stopped"),
    };
    assert!(notice.starts_with("refused a connection"), "{notice}");
    assert!(desk.network.link(&stranger_key).is_none());

    // The stranger sees its dial fail, never a link.
    let notice = match timeout(WAIT, stranger.events.recv())
        .await
        .expect("the stranger notes the failed dial")
    {
        Some(NetEvent::Notice(text)) => text,
        Some(other) => panic!("the stranger reported {other:?}"),
        None => panic!("the network stopped"),
    };
    // In TLS 1.3 the dialer finishes first, so it learns of the refusal as an aborted connection.
    assert!(notice.starts_with("cannot reach"), "{notice}");
    assert!(
        notice.contains("ApplicationVerificationFailure"),
        "{notice}"
    );
    // And it hears that the desk refused its key, so it can say the desk forgot it.
    match timeout(WAIT, stranger.events.recv()).await {
        Ok(Some(NetEvent::Rejected { peer })) => assert_eq!(peer, desk.identity.fingerprint()),
        other => panic!("expected the refusal, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_dials_settle_on_one_link() {
    let (a, b) = pair();
    let (fa, fb) = (a.fingerprint(), b.fingerprint());
    let desk = Device::start("desk", a, &[fb]);
    let laptop = Device::start("laptop", b, &[fa]);
    desk.network.keep_dialing(fb, Some(laptop.address()));
    laptop.network.keep_dialing(fa, Some(desk.address()));

    // Give both dials time to land and the duplicate time to close.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let from_desk = desk.network.link(&fb).expect("the desk holds a link");
    let from_laptop = laptop.network.link(&fa).expect("the laptop holds a link");
    // Both kept the link the smaller fingerprint opened: the same connection, seen from each end.
    assert_eq!(
        from_desk.remote_address(),
        laptop.network.local_addr().unwrap()
    );
    assert_eq!(
        from_laptop.remote_address(),
        desk.network.local_addr().unwrap()
    );
    assert!(from_desk.send(Message::Leave { epoch: 1 }));
    let mut laptop = laptop;
    loop {
        match laptop.next().await {
            NetEvent::Message { message, id, .. } => {
                assert_eq!(message, Message::Leave { epoch: 1 });
                assert_eq!(id, from_laptop.id(), "the message arrived on the kept link");
                break;
            }
            NetEvent::Up(_) | NetEvent::Down { .. } => {}
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_starts_again_is_taken_back_at_once() {
    let (a, b) = pair();
    let (fa, fb) = (a.fingerprint(), b.fingerprint());
    // The device with the larger key dials; the other keeps the link it did not open only when
    // it comes from a new run of mkc.
    let (small, large) = if fa < fb { (a, b) } else { (b, a) };
    let (small_key, large_key) = (small.fingerprint(), large.fingerprint());
    let large_der = large.secret_pkcs8().to_vec();
    let session_hello = |name: &str, session: &str| {
        let mut hello = hello(name);
        hello
            .capabilities
            .push(Capability::new(&format!("session:{session}"), 0));
        hello
    };
    let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let (small_net, mut small_events) = Network::start(
        local,
        &small,
        Trust::new([large_key]),
        session_hello("small", "1"),
    )
    .unwrap();
    let address = small_net.local_addr().unwrap().to_string();
    let start_large = |session: &str| {
        let identity = Identity::from_pkcs8(&large_der).unwrap();
        let (network, events) = Network::start(
            local,
            &identity,
            Trust::new([small_key]),
            session_hello("large", session),
        )
        .unwrap();
        network.keep_dialing(small_key, Some(address.clone()));
        (network, events)
    };
    let (first, _first_events) = start_large("a");
    let up = |events: &mut UnboundedReceiver<NetEvent>| {
        let mut events = std::mem::replace(events, tokio::sync::mpsc::unbounded_channel().1);
        async move {
            loop {
                match timeout(WAIT, events.recv()).await {
                    Ok(Some(NetEvent::Up(link))) => return (link, events),
                    Ok(Some(_)) => {}
                    other => panic!("expected a link, got {other:?}"),
                }
            }
        }
    };
    let (_, rest) = up(&mut small_events).await;
    small_events = rest;
    // The large device's mkc ends without closing, as a crash would, and starts again.
    std::mem::forget(first);
    let started = std::time::Instant::now();
    let (_second, _second_events) = start_large("b");
    let (link, _) = up(&mut small_events).await;
    assert_eq!(link.hello().name, "large");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the new run waited {:?} for the old link to time out",
        started.elapsed()
    );
}

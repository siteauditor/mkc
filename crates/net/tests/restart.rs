//! A network started again on the same port, as a reload does.

use std::net::SocketAddr;
use std::time::Duration;

use mkc_net::{Identity, Network, Trust};
use mkc_proto::message::Hello;

fn hello() -> Hello {
    Hello {
        protocol: 0,
        name: "desk".into(),
        os: "test".into(),
        version: "0.1.0".into(),
        capabilities: Vec::new(),
        monitors: Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_can_listen_on_the_same_port_at_once() {
    let identity = Identity::generate().unwrap();
    let peer = Identity::generate().unwrap().fingerprint();
    let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let (network, events) = Network::start(local, &identity, Trust::new([peer]), hello()).unwrap();
    let port = network.local_addr().unwrap();
    // A peer that never answers keeps a dial in progress, as a peer that is restarting does.
    network.keep_dialing(peer, Some("192.0.2.1:9".into()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    network.close();
    let _ = tokio::time::timeout(Duration::from_secs(1), network.wait_idle()).await;
    drop(events);
    network.released().await;
    // The endpoint's driver drops the socket as it finishes, a moment after the last handle.
    let mut again = Network::start(port, &identity, Trust::new([peer]), hello());
    for _ in 0..30 {
        if again.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        again = Network::start(port, &identity, Trust::new([peer]), hello());
    }
    assert!(again.is_ok(), "{:#}", again.err().unwrap());
}

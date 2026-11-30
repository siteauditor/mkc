//! Discovery over real multicast. Ignored by default, since CI runners may not pass multicast:
//! run it with `cargo test -p mkc-net --test discovery -- --ignored`.

use std::time::Duration;

use mkc_net::{Advert, Discovery, Fingerprint, Identity, Nearby, Sighting};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

fn advert(name: &str, port: u16, pairing: bool) -> Advert {
    Advert {
        fingerprint: Identity::generate().unwrap().fingerprint(),
        name: name.into(),
        os: "test".into(),
        port,
        pairing,
    }
}

/// Waits until `sightings` reports `whom` as `wanted` describes it.
async fn sees(
    sightings: &mut UnboundedReceiver<Sighting>,
    whom: Fingerprint,
    wanted: impl Fn(&Nearby) -> bool,
) -> Nearby {
    let found = timeout(Duration::from_secs(15), async {
        loop {
            match sightings.recv().await {
                Some(Sighting::Seen(nearby)) if nearby.fingerprint == whom && wanted(&nearby) => {
                    return nearby;
                }
                Some(_) => {}
                None => panic!("discovery stopped"),
            }
        }
    })
    .await;
    found.expect("no sighting within 15 s")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs multicast on a network interface"]
async fn machines_find_each_other_and_see_pairing_open() {
    let (one, two) = (advert("one", 24901, false), advert("two", 24902, true));
    let (first, second) = (one.fingerprint, two.fingerprint);
    let (one, mut seen_by_one) = Discovery::start(one).unwrap();
    let (_two, mut seen_by_two) = Discovery::start(two).unwrap();

    let two_seen = sees(&mut seen_by_one, second, |_| true).await;
    assert_eq!(two_seen.name, "two");
    assert!(two_seen.pairing);
    assert!(!two_seen.addresses.is_empty());
    assert!(
        two_seen
            .addresses
            .iter()
            .all(|address| address.port() == 24902)
    );

    let one_seen = sees(&mut seen_by_two, first, |_| true).await;
    assert!(!one_seen.pairing);

    // Opening pairing is announced again.
    one.set_pairing(true).unwrap();
    sees(&mut seen_by_two, first, |nearby| nearby.pairing).await;
}

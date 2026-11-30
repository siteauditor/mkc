//! The QUIC endpoint: dialing, accepting, the `Hello` exchange, and one [`Link`] per peer.
//!
//! Every connection is authenticated before mkc reads a byte from it: the TLS handshake admits
//! only trusted keys. The dialer then opens the control stream, both sides send `Hello`, and the
//! link is reported up. If both sides dial at once, both keep the link opened by the device with
//! the smaller fingerprint, so they settle on the same one.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use mkc_proto::frame::{self, HEADER, MAX_CONTROL, MAX_TRANSFER};
use mkc_proto::message::{Hello, PROTOCOL};
use mkc_proto::{Message, Transfer};
use rustls::pki_types::CertificateDer;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

use crate::identity::{Fingerprint, Identity};
use crate::tls::{self, Trust};

/// How long a peer may take to complete the handshake or send its `Hello`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest pause between dial attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(10);
/// The server name dialers present; peers are identified by their keys, never by name.
const SERVER_NAME: &str = "mkc";

/// Why mkc closed a connection, as the QUIC close code tells the peer.
mod close {
    use quinn::VarInt;
    pub const DONE: VarInt = VarInt::from_u32(0);
    pub const DUPLICATE: VarInt = VarInt::from_u32(1);
    pub const PROTOCOL: VarInt = VarInt::from_u32(2);
    pub const UNEXPECTED_PEER: VarInt = VarInt::from_u32(3);
}

/// The send priority of the control stream, above every bulk transfer.
const CONTROL_PRIORITY: i32 = 10;

/// What the network reports.
#[derive(Debug)]
pub enum NetEvent {
    /// A peer is connected and has sent its `Hello`.
    Up(Link),
    /// The link `id` to `peer` ended.
    Down {
        peer: Fingerprint,
        id: usize,
        reason: String,
    },
    /// A control message arrived on link `id`.
    Message {
        peer: Fingerprint,
        id: usize,
        message: Message,
    },
    /// A bulk transfer arrived on link `id`.
    Transfer {
        peer: Fingerprint,
        id: usize,
        transfer: Transfer,
    },
    /// Worth logging, but changes no state: a failed dial, a refused device.
    Notice(String),
}

/// An authenticated connection to a peer, with its control stream open. Clones share it.
#[derive(Debug, Clone)]
pub struct Link {
    peer: Fingerprint,
    hello: Arc<Hello>,
    id: usize,
    initiated_by_us: bool,
    connection: quinn::Connection,
    outbox: mpsc::UnboundedSender<Message>,
}

impl Link {
    pub fn peer(&self) -> Fingerprint {
        self.peer
    }

    /// The peer's `Hello`.
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// Identifies this connection among the peer's successive ones.
    pub fn id(&self) -> usize {
        self.id
    }

    pub fn remote_address(&self) -> SocketAddr {
        self.connection.remote_address()
    }

    /// QUIC's current estimate of the round-trip time.
    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }

    /// Queues a control message; false once the link is gone.
    pub fn send(&self, message: Message) -> bool {
        self.outbox.send(message).is_ok()
    }

    /// Sends a transfer on a stream of its own, so it never delays control messages.
    pub fn send_transfer(&self, transfer: Transfer) {
        let connection = self.connection.clone();
        tokio::spawn(async move {
            let Ok(bytes) = frame::encode_transfer(&transfer) else {
                return;
            };
            let Ok(mut stream) = connection.open_uni().await else {
                return;
            };
            // Bulk streams keep the default priority, below the control stream's.
            if stream.write_all(&bytes).await.is_ok() {
                let _ = stream.finish();
                let _ = stream.stopped().await;
            }
        });
    }
}

/// The QUIC endpoint and the links it holds.
#[derive(Clone)]
pub struct Network {
    shared: Arc<Shared>,
}

struct Shared {
    endpoint: quinn::Endpoint,
    client: quinn::ClientConfig,
    me: Fingerprint,
    hello: Hello,
    events: mpsc::UnboundedSender<NetEvent>,
    links: Mutex<HashMap<Fingerprint, Link>>,
}

impl Network {
    /// Listens on `address` for trusted peers. `hello` is what this device tells each peer.
    pub fn start(
        address: SocketAddr,
        identity: &Identity,
        trust: Trust,
        hello: Hello,
    ) -> Result<(Self, mpsc::UnboundedReceiver<NetEvent>)> {
        let server = tls::server_config(identity, trust.clone())?;
        let client = tls::client_config(identity, trust)?;
        let endpoint = quinn::Endpoint::server(server, address)
            .with_context(|| format!("listening on UDP {address}"))?;
        let (events, receiver) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            endpoint,
            client,
            me: identity.fingerprint(),
            hello,
            events,
            links: Mutex::default(),
        });
        tokio::spawn(accept_loop(Arc::clone(&shared)));
        Ok((Self { shared }, receiver))
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.shared.endpoint.local_addr()?)
    }

    /// Keeps a link to `peer` up by dialing `address` (`host:port`) whenever there is none,
    /// backing off while it fails.
    pub fn keep_dialing(&self, peer: Fingerprint, address: String) {
        tokio::spawn(dial_loop(Arc::clone(&self.shared), peer, address));
    }

    /// The current link to `peer`, if any.
    pub fn link(&self, peer: &Fingerprint) -> Option<Link> {
        self.shared.links().get(peer).cloned()
    }

    /// Closes every connection and stops listening.
    pub fn close(&self) {
        self.shared.endpoint.close(close::DONE, b"shutting down");
    }

    /// Waits until the peers have heard that the connections closed.
    pub async fn wait_idle(&self) {
        self.shared.endpoint.wait_idle().await;
    }
}

impl Shared {
    fn links(&self) -> std::sync::MutexGuard<'_, HashMap<Fingerprint, Link>> {
        self.links.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn emit(&self, event: NetEvent) {
        let _ = self.events.send(event);
    }

    /// Adds a link, settling duplicates; false if the link should close instead.
    fn register(&self, link: &Link) -> bool {
        let mut links = self.links();
        if let Some(existing) = links.get(&link.peer) {
            // The device with the smaller fingerprint opens the link both sides keep.
            let we_open = self.me < link.peer;
            if link.initiated_by_us != we_open {
                return false;
            }
            let existing = existing.clone();
            existing
                .connection
                .close(close::DUPLICATE, b"replaced by a newer connection");
            self.emit(NetEvent::Down {
                peer: existing.peer,
                id: existing.id,
                reason: "replaced by a newer connection".into(),
            });
        }
        links.insert(link.peer, link.clone());
        self.emit(NetEvent::Up(link.clone()));
        true
    }

    fn unregister(&self, link: &Link, reason: String) {
        let mut links = self.links();
        if links
            .get(&link.peer)
            .is_some_and(|current| current.id == link.id)
        {
            links.remove(&link.peer);
            self.emit(NetEvent::Down {
                peer: link.peer,
                id: link.id,
                reason,
            });
        }
    }
}

async fn accept_loop(shared: Arc<Shared>) {
    while let Some(incoming) = shared.endpoint.accept().await {
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let remote = incoming.remote_address();
            let connecting = match incoming.accept() {
                Ok(connecting) => connecting,
                Err(err) => {
                    shared.emit(NetEvent::Notice(format!(
                        "dropped a connection attempt from {remote}: {err}"
                    )));
                    return;
                }
            };
            match timeout(HANDSHAKE_TIMEOUT, connecting).await {
                Ok(Ok(connection)) => {
                    if let Err(err) = run_link(Arc::clone(&shared), connection, false, None).await {
                        shared.emit(NetEvent::Notice(format!(
                            "the connection from {remote} failed: {err:#}"
                        )));
                    }
                }
                Ok(Err(err)) => shared.emit(NetEvent::Notice(format!(
                    "refused a connection from {remote}: {err}"
                ))),
                Err(_) => shared.emit(NetEvent::Notice(format!(
                    "{remote} did not finish its handshake"
                ))),
            }
        });
    }
}

async fn dial_loop(shared: Arc<Shared>, peer: Fingerprint, address: String) {
    let mut backoff = Duration::from_secs(1);
    let mut failures = 0u32;
    loop {
        if shared.links().contains_key(&peer) {
            sleep(Duration::from_secs(1)).await;
            continue;
        }
        let attempt = async {
            let connection = dial(&shared, &address).await?;
            run_link(Arc::clone(&shared), connection, true, Some(peer)).await
        };
        match attempt.await {
            Ok(()) => {
                failures = 0;
                backoff = Duration::from_secs(1);
                sleep(Duration::from_secs(1)).await;
            }
            Err(err) => {
                // Report the first failure of a run, then only now and then.
                if failures.is_multiple_of(30) {
                    shared.emit(NetEvent::Notice(format!("cannot reach {address}: {err:#}")));
                }
                failures += 1;
                sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

async fn dial(shared: &Shared, address: &str) -> Result<quinn::Connection> {
    let remote = tokio::net::lookup_host(address)
        .await
        .with_context(|| format!("looking up {address}"))?
        .find(SocketAddr::is_ipv4)
        .with_context(|| format!("{address} has no IPv4 address"))?;
    let connecting = shared
        .endpoint
        .connect_with(shared.client.clone(), remote, SERVER_NAME)?;
    timeout(HANDSHAKE_TIMEOUT, connecting)
        .await
        .map_err(|_| anyhow!("no answer within {} s", HANDSHAKE_TIMEOUT.as_secs()))?
        .map_err(Into::into)
}

/// The fingerprint of the key the peer authenticated with.
fn peer_fingerprint(connection: &quinn::Connection) -> Option<Fingerprint> {
    let identity = connection.peer_identity()?;
    let certificates = identity.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    Fingerprint::of_certificate(certificates.first()?).ok()
}

/// Runs a connection from the `Hello` exchange until it ends. An error means the link never came
/// up; losing a duplicate to an existing link is not one.
async fn run_link(
    shared: Arc<Shared>,
    connection: quinn::Connection,
    initiated_by_us: bool,
    expected: Option<Fingerprint>,
) -> Result<()> {
    let Some(peer) = peer_fingerprint(&connection) else {
        connection.close(close::PROTOCOL, b"no certificate");
        bail!("the peer presented no usable certificate");
    };
    if let Some(expected) = expected
        && expected != peer
    {
        connection.close(close::UNEXPECTED_PEER, b"not the expected device");
        bail!("the device there is {peer}, not the expected {expected}");
    }
    let opened = timeout(
        HANDSHAKE_TIMEOUT,
        open_control(&shared, &connection, initiated_by_us),
    )
    .await
    .map_err(|_| anyhow!("no Hello within {} s", HANDSHAKE_TIMEOUT.as_secs()))
    .and_then(|opened| opened);
    let (mut send, mut recv, hello) = match opened {
        Ok(opened) => opened,
        Err(err) => {
            connection.close(close::PROTOCOL, b"handshake failed");
            return Err(err);
        }
    };
    let (outbox, mut queue) = mpsc::unbounded_channel::<Message>();
    let link = Link {
        peer,
        hello: Arc::new(hello),
        id: connection.stable_id(),
        initiated_by_us,
        connection: connection.clone(),
        outbox,
    };
    if !shared.register(&link) {
        connection.close(close::DUPLICATE, b"a connection already exists");
        return Ok(());
    }

    let writer = tokio::spawn(async move {
        while let Some(message) = queue.recv().await {
            let Ok(bytes) = frame::encode_message(&message) else {
                continue;
            };
            if send.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let transfers = tokio::spawn(accept_transfers(
        Arc::clone(&shared),
        connection.clone(),
        peer,
        link.id,
    ));
    let reason = loop {
        match read_message(&mut recv).await {
            Ok(message) => shared.emit(NetEvent::Message {
                peer,
                id: link.id,
                message,
            }),
            Err(err) => break err,
        }
    };
    let reason = match connection.close_reason() {
        Some(closed) => closed.to_string(),
        None => {
            connection.close(close::PROTOCOL, b"bad control stream");
            format!("{reason:#}")
        }
    };
    writer.abort();
    transfers.abort();
    shared.unregister(&link, reason);
    Ok(())
}

/// Opens or accepts the control stream and exchanges `Hello`s.
async fn open_control(
    shared: &Shared,
    connection: &quinn::Connection,
    initiated_by_us: bool,
) -> Result<(quinn::SendStream, quinn::RecvStream, Hello)> {
    let (mut send, mut recv) = if initiated_by_us {
        connection.open_bi().await?
    } else {
        connection.accept_bi().await?
    };
    send.set_priority(CONTROL_PRIORITY)?;
    let hello = frame::encode_message(&Message::Hello(shared.hello.clone()))?;
    send.write_all(&hello).await?;
    match read_message(&mut recv).await? {
        Message::Hello(hello) if hello.protocol == PROTOCOL => Ok((send, recv, hello)),
        Message::Hello(hello) => bail!(
            "the peer speaks protocol {}, and this build {PROTOCOL}",
            hello.protocol
        ),
        other => bail!("the peer began with {other:?} instead of Hello"),
    }
}

async fn read_frame(recv: &mut quinn::RecvStream, max: usize) -> Result<Vec<u8>> {
    let mut header = [0; HEADER];
    recv.read_exact(&mut header).await?;
    let len = frame::payload_len(header, max)?;
    let mut payload = vec![0; len];
    recv.read_exact(&mut payload).await?;
    Ok(payload)
}

async fn read_message(recv: &mut quinn::RecvStream) -> Result<Message> {
    let payload = read_frame(recv, MAX_CONTROL).await?;
    Ok(frame::decode_message(&payload)?)
}

async fn accept_transfers(
    shared: Arc<Shared>,
    connection: quinn::Connection,
    peer: Fingerprint,
    id: usize,
) {
    while let Ok(mut recv) = connection.accept_uni().await {
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let transfer = async {
                let payload = read_frame(&mut recv, MAX_TRANSFER).await?;
                anyhow::Ok(frame::decode_transfer(&payload)?)
            };
            match transfer.await {
                Ok(transfer) => shared.emit(NetEvent::Transfer { peer, id, transfer }),
                Err(err) => shared.emit(NetEvent::Notice(format!(
                    "dropped a transfer from {peer}: {err:#}"
                ))),
            }
            let _ = recv.stop(0u32.into());
        });
    }
}

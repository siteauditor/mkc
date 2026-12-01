//! The QUIC endpoint: dialing, accepting, the `Hello` exchange, and one [`Link`] per peer.
//!
//! Every connection is authenticated before mkc reads a byte from it: the TLS handshake admits
//! only trusted keys. The dialer then opens the control stream, both sides send `Hello`, and the
//! link is reported up. If both sides dial at once, both keep the link opened by the device with
//! the smaller fingerprint, so they settle on the same one.
//!
//! While this device shows a pairing code, the handshake also admits unknown keys, but only a
//! pairing connection (ALPN `mkc-pair/0`) gets anywhere with one: see [`crate::pairing`]. A link
//! still needs a trusted key.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use mkc_proto::frame::{self, HEADER, MAX_CONTROL, MAX_TRANSFER};
use mkc_proto::message::{Hello, PROTOCOL};
use mkc_proto::pairing::{ALPN_PAIR, About};
use mkc_proto::{Message, Transfer};
use rustls::pki_types::CertificateDer;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::identity::{Fingerprint, Identity};
use crate::pairing::{self, Check, PAIRING_TIMEOUT, Paired, PairingCode};
use crate::tls::{self, Trust};

/// How long a peer may take to complete the handshake or send its `Hello`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest pause between dial attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(10);
/// The server name dialers present; peers are identified by their keys, never by name.
const SERVER_NAME: &str = "mkc";
/// Why a pairing never started: the other machine did not answer.
pub const UNREACHABLE: &str = "could not reach that machine";

/// Why mkc closed a connection, as the QUIC close code tells the peer.
mod close {
    use quinn::VarInt;
    pub const DONE: VarInt = VarInt::from_u32(0);
    pub const DUPLICATE: VarInt = VarInt::from_u32(1);
    pub const PROTOCOL: VarInt = VarInt::from_u32(2);
    pub const UNEXPECTED_PEER: VarInt = VarInt::from_u32(3);
    pub const PAIRING_REFUSED: VarInt = VarInt::from_u32(4);
}

/// The send priority of the control stream, above every bulk transfer.
const CONTROL_PRIORITY: i32 = 10;

/// What the network reports.
#[derive(Debug)]
pub enum NetEvent {
    /// A peer is connected and has sent its `Hello`.
    Up(Link),
    /// `peer` refused this device's key: it forgot this device, or never paired with it.
    Rejected { peer: Fingerprint },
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
    /// A device proved it knows the code this device shows, and was accepted. The code is spent.
    Paired(Paired),
    /// An attempt to pair with the code this device shows failed, which spends the code.
    PairingFailed(String),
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

    /// Sends `message` as a datagram, which a lost packet never holds back and which is never
    /// resent. Only a message that [`Message::may_travel_as_datagram`] goes so, to a peer that
    /// takes datagrams; any other goes on the control stream, as does one QUIC cannot send.
    pub fn send_datagram(&self, message: Message) -> bool {
        if message.may_travel_as_datagram()
            && let Ok(bytes) = frame::encode_datagram(&message)
            // A full send buffer drops the oldest datagram for this one: stale motion goes first.
            && self.connection.send_datagram(bytes::Bytes::from(bytes)).is_ok()
        {
            return true;
        }
        self.send(message)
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
    /// For dialing a device to pair with, whose key is not trusted yet.
    pairing_client: quinn::ClientConfig,
    me: Fingerprint,
    trust: Trust,
    hello: Hello,
    events: mpsc::UnboundedSender<NetEvent>,
    links: Mutex<HashMap<Fingerprint, Link>>,
    /// Where each peer may be reached.
    targets: Mutex<HashMap<Fingerprint, Targets>>,
    /// The code this device shows, while it shows one.
    window: Mutex<Option<Window>>,
    /// Whether the TLS handshake admits unknown keys: exactly while `window` holds a code.
    admit_unknown: Arc<AtomicBool>,
    /// Set when the network closes, which ends the dial loops at once.
    stop: watch::Sender<bool>,
    /// Refused connection attempts, reported once a while per address.
    refusals: Mutex<Refusals>,
}

/// How often refused attempts from one address are reported.
const REFUSALS_EVERY: Duration = Duration::from_secs(600);
/// How many addresses' refusals are counted; attempts from others go unreported.
const REFUSALS_KEPT: usize = 256;

/// Refused connection attempts by address: when one was last reported, and how many since.
#[derive(Default)]
struct Refusals(HashMap<IpAddr, (Instant, u32)>);

impl Refusals {
    /// The notice to report for a refusal from `from`, if one is due: the first; [`Self::due`]
    /// sums up the rest at most every [`REFUSALS_EVERY`]. Anyone may reach mkc's port, and a log
    /// line for each attempt would let them fill the disk.
    fn note(&mut self, from: IpAddr, now: Instant, what: String) -> Option<String> {
        if let Some((_, since)) = self.0.get_mut(&from) {
            *since += 1;
            return None;
        }
        if self.0.len() >= REFUSALS_KEPT {
            return None;
        }
        self.0.insert(from, (now, 0));
        Some(what)
    }

    /// The attempts refused since the last report from each address, as one notice per address
    /// whose report is due again.
    fn due(&mut self, now: Instant) -> Vec<String> {
        let mut notices = Vec::new();
        self.0.retain(|from, (reported, since)| {
            if now.duration_since(*reported) < REFUSALS_EVERY {
                return true;
            }
            if *since > 0 {
                notices.push(format!(
                    "refused {since} more connection attempts from {from} in the last {} min",
                    REFUSALS_EVERY.as_secs() / 60
                ));
            }
            false
        });
        notices
    }
}

/// Where a peer may be reached.
#[derive(Default)]
struct Targets {
    /// From the settings, as `host:port`.
    configured: Option<String>,
    /// Where discovery last saw it.
    found: Vec<SocketAddr>,
    /// Whether a dial loop runs for it.
    dialing: bool,
}

/// An open invitation to pair: one attempt, with this code.
struct Window {
    code: PairingCode,
    about: About,
    check: Check,
}

impl Network {
    /// Listens on `address` for trusted peers. `hello` is what this device tells each peer.
    pub fn start(
        address: SocketAddr,
        identity: &Identity,
        trust: Trust,
        hello: Hello,
    ) -> Result<(Self, mpsc::UnboundedReceiver<NetEvent>)> {
        let admit_unknown = Arc::new(AtomicBool::new(false));
        let server = tls::server_config(identity, trust.clone(), Arc::clone(&admit_unknown))?;
        let client = tls::client_config(identity, trust.clone())?;
        let pairing_client = tls::pairing_client_config(identity)?;
        let endpoint = quinn::Endpoint::server(server, address)
            .with_context(|| format!("listening on UDP {address}"))?;
        let (events, receiver) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            endpoint,
            client,
            pairing_client,
            me: identity.fingerprint(),
            trust,
            hello,
            events,
            links: Mutex::default(),
            targets: Mutex::default(),
            window: Mutex::default(),
            admit_unknown,
            stop: watch::Sender::new(false),
            refusals: Mutex::default(),
        });
        tokio::spawn(accept_loop(Arc::clone(&shared)));
        Ok((Self { shared }, receiver))
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.shared.endpoint.local_addr()?)
    }

    /// Keeps a link to `peer` up by dialing it whenever there is none, backing off while that
    /// fails: at `address` (`host:port`) if given, and wherever [`Network::found`] says.
    /// Calling it again replaces the address.
    pub fn keep_dialing(&self, peer: Fingerprint, address: Option<String>) {
        self.shared
            .update_targets(peer, |targets| targets.configured = address);
    }

    /// Stops dialing `peer` and closes its link, as it is no longer paired. Take it out of the
    /// [`Trust`] too, so that it cannot connect again.
    pub fn forget(&self, peer: &Fingerprint) {
        if let Some(targets) = self.shared.targets().get_mut(peer) {
            targets.configured = None;
            targets.found.clear();
        }
        let link = self.shared.links().get(peer).cloned();
        if let Some(link) = link {
            link.connection
                .close(close::UNEXPECTED_PEER, b"no longer paired");
        }
    }

    /// Notes where discovery saw a trusted `peer`, and dials it there whenever there is no link.
    pub fn found(&self, peer: Fingerprint, addresses: Vec<SocketAddr>) {
        if self.shared.trust.contains(&peer) {
            self.shared
                .update_targets(peer, |targets| targets.found = addresses);
        }
    }

    /// Shows `code`: until [`Network::close_pairing`], one device that knows it may pair with
    /// this one, if `check` agrees. The outcome arrives as [`NetEvent::Paired`] or
    /// [`NetEvent::PairingFailed`].
    pub fn open_pairing(&self, code: PairingCode, about: About, check: Check) {
        *self.shared.window() = Some(Window { code, about, check });
        self.shared.admit_unknown.store(true, Ordering::SeqCst);
    }

    /// Stops showing a pairing code.
    pub fn close_pairing(&self) {
        self.shared.admit_unknown.store(false, Ordering::SeqCst);
        self.shared.window().take();
    }

    /// Pairs with the device at one of `addresses`, which shows `code`. `about` reaches it only
    /// once the code checked out.
    pub async fn pair(
        &self,
        addresses: &[SocketAddr],
        code: &PairingCode,
        about: &About,
    ) -> Result<Paired> {
        let shared = &self.shared;
        let connection = dial_any(shared, &shared.pairing_client, addresses)
            .await
            .context(UNREACHABLE)?;
        let address = connection.remote_address();
        let result = timeout(
            PAIRING_TIMEOUT,
            pairing::initiate(&connection, shared.me, code, about),
        )
        .await
        .unwrap_or_else(|_| Err(anyhow!("the other machine took too long to answer")));
        match result {
            Ok((peer, about)) => {
                connection.close(close::DONE, b"paired");
                Ok(Paired {
                    peer,
                    about,
                    address,
                })
            }
            Err(err) => {
                connection.close(close::PAIRING_REFUSED, b"pairing failed");
                Err(err)
            }
        }
    }

    /// The current link to `peer`, if any.
    pub fn link(&self, peer: &Fingerprint) -> Option<Link> {
        self.shared.links().get(peer).cloned()
    }

    /// Closes every connection, stops dialing and stops listening.
    pub fn close(&self) {
        self.shared.stop.send_replace(true);
        self.shared.endpoint.close(close::DONE, b"shutting down");
    }

    /// Waits until the peers have heard that the connections closed.
    pub async fn wait_idle(&self) {
        self.shared.endpoint.wait_idle().await;
    }

    /// Waits, for three seconds at most, until nothing holds the endpoint any more, so that a
    /// new network can listen on the same port at once, as a reload needs. Call it after
    /// [`Network::close`].
    pub async fn released(self) {
        let shared = Arc::downgrade(&self.shared);
        drop(self);
        for _ in 0..150 {
            if shared.strong_count() == 0 {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Shared {
    fn links(&self) -> MutexGuard<'_, HashMap<Fingerprint, Link>> {
        self.links.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn window(&self) -> MutexGuard<'_, Option<Window>> {
        self.window.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn targets(&self) -> MutexGuard<'_, HashMap<Fingerprint, Targets>> {
        self.targets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes where `peer` may be reached, and starts dialing it if nothing does yet.
    fn update_targets(self: &Arc<Self>, peer: Fingerprint, change: impl FnOnce(&mut Targets)) {
        let start = {
            let mut targets = self.targets();
            let targets = targets.entry(peer).or_default();
            change(targets);
            !std::mem::replace(&mut targets.dialing, true)
        };
        if start {
            tokio::spawn(dial_loop(Arc::clone(self), peer));
        }
    }

    /// Every IPv4 address `peer` may be at: where discovery saw it first, then the settings'.
    async fn candidates(&self, peer: &Fingerprint) -> Result<Vec<SocketAddr>> {
        let (configured, mut candidates) = match self.targets().get(peer) {
            Some(targets) => (targets.configured.clone(), targets.found.clone()),
            None => (None, Vec::new()),
        };
        if let Some(address) = configured {
            let resolved = tokio::net::lookup_host(&address)
                .await
                .with_context(|| format!("looking up {address}"))?;
            candidates.extend(resolved);
        }
        let mut unique = Vec::new();
        for candidate in candidates {
            if candidate.is_ipv4() && !unique.contains(&candidate) {
                unique.push(candidate);
            }
        }
        Ok(unique)
    }

    fn emit(&self, event: NetEvent) {
        let _ = self.events.send(event);
    }

    /// Reports a refused connection attempt from `remote`, unless one from there was reported
    /// lately.
    fn refused(&self, remote: SocketAddr, what: String) {
        let now = Instant::now();
        let mut refusals = self.refusals.lock().unwrap_or_else(PoisonError::into_inner);
        let mut notices = refusals.due(now);
        notices.extend(refusals.note(remote.ip(), now, what));
        drop(refusals);
        for notice in notices {
            self.emit(NetEvent::Notice(notice));
        }
    }

    /// Adds a link, settling duplicates; false if the link should close instead.
    fn register(&self, link: &Link) -> bool {
        let mut links = self.links();
        if let Some(existing) = links.get(&link.peer) {
            // A peer that started again since the old link was made cannot use that link any
            // more: its new one wins at once, rather than once the old one times out.
            let restarted = match (session(&existing.hello), session(&link.hello)) {
                (Some(old), Some(new)) => old != new,
                _ => false,
            };
            // Otherwise the device with the smaller fingerprint opens the link both sides keep.
            let we_open = self.me < link.peer;
            if !restarted && link.initiated_by_us != we_open {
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

/// The capability that marks a run of mkc: `session:` and a number each run picks anew.
pub const SESSION_PREFIX: &str = "session:";

/// The run of mkc that sent `hello`, if it says.
fn session(hello: &Hello) -> Option<&str> {
    hello
        .capabilities
        .iter()
        .find_map(|capability| capability.name.strip_prefix(SESSION_PREFIX))
}

async fn accept_loop(shared: Arc<Shared>) {
    while let Some(incoming) = shared.endpoint.accept().await {
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let remote = incoming.remote_address();
            let connecting = match incoming.accept() {
                Ok(connecting) => connecting,
                Err(err) => {
                    shared.refused(
                        remote,
                        format!("dropped a connection attempt from {remote}: {err}"),
                    );
                    return;
                }
            };
            match timeout(HANDSHAKE_TIMEOUT, connecting).await {
                Ok(Ok(connection)) if is_pairing(&connection) => {
                    answer_pairing(&shared, connection).await;
                }
                Ok(Ok(connection)) => {
                    let linked = run_link(Arc::clone(&shared), connection, false, None).await;
                    // A device that reached this one at two addresses drops one, as a
                    // duplicate: nothing went wrong.
                    if let Err(err) = linked
                        && !closed_as_duplicate(&err)
                    {
                        shared.emit(NetEvent::Notice(format!(
                            "the connection from {remote} failed: {err:#}"
                        )));
                    }
                }
                Ok(Err(err)) => {
                    shared.refused(remote, format!("refused a connection from {remote}: {err}"));
                }
                Err(_) => {
                    shared.refused(remote, format!("{remote} did not finish its handshake"));
                }
            }
        });
    }
}

/// Whether the peer closed the connection as a duplicate of another.
fn closed_as_duplicate(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<quinn::ConnectionError>(),
            Some(quinn::ConnectionError::ApplicationClosed(closed))
                if closed.error_code == close::DUPLICATE
        )
    })
}

/// Keeps dialing `peer` whenever there is no link to it, until the network closes. Ending at
/// once matters: the loop holds the endpoint, and with it the port.
async fn dial_loop(shared: Arc<Shared>, peer: Fingerprint) {
    let mut stop = shared.stop.subscribe();
    tokio::select! {
        _ = stop.wait_for(|stopped| *stopped) => {}
        () = dial_while_needed(&shared, peer) => {}
    }
}

async fn dial_while_needed(shared: &Arc<Shared>, peer: Fingerprint) {
    let mut backoff = Duration::from_secs(1);
    let mut failures = 0u32;
    while !shared.events.is_closed() {
        if shared.links().contains_key(&peer) {
            sleep(Duration::from_secs(1)).await;
            continue;
        }
        let mut tried = String::new();
        let attempt = async {
            let candidates = shared.candidates(&peer).await?;
            if candidates.is_empty() {
                // Nowhere to dial yet: wait to be dialed, or for discovery.
                return Ok(false);
            }
            tried = candidates
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" or ");
            let connection = dial_any(shared, &shared.client, &candidates).await?;
            run_link(Arc::clone(shared), connection, true, Some(peer)).await?;
            Ok(true)
        };
        let outcome: Result<bool> = attempt.await;
        match outcome {
            Ok(dialed) => {
                if dialed {
                    failures = 0;
                    backoff = Duration::from_secs(1);
                }
                sleep(Duration::from_secs(1)).await;
            }
            Err(err) => {
                // Report the first failure of a run, then only now and then.
                if failures.is_multiple_of(30) {
                    let place = if tried.is_empty() {
                        peer.to_string()
                    } else {
                        tried
                    };
                    shared.emit(NetEvent::Notice(format!("cannot reach {place}: {err:#}")));
                    if refused_this_key(&err) {
                        shared.emit(NetEvent::Rejected { peer });
                    }
                }
                failures += 1;
                sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// Whether a dial failed because the other side's TLS refused this device's certificate, as a
/// device does that no longer trusts this one.
fn refused_this_key(err: &anyhow::Error) -> bool {
    // TLS alerts travel as QUIC's crypto errors, 0x100 plus the alert: bad_certificate (42),
    // certificate_unknown (46), unknown_ca (48), access_denied (49), which mkc's own verifier
    // sends, and certificate_required (116).
    const REFUSALS: [u64; 5] = [0x100 + 42, 0x100 + 46, 0x100 + 48, 0x100 + 49, 0x100 + 116];
    err.chain().any(
        |cause| match cause.downcast_ref::<quinn::ConnectionError>() {
            Some(quinn::ConnectionError::ConnectionClosed(closed)) => {
                REFUSALS.contains(&u64::from(closed.error_code))
            }
            Some(quinn::ConnectionError::TransportError(error)) => {
                REFUSALS.contains(&u64::from(error.code))
            }
            _ => false,
        },
    )
}

/// Dials every address at once, and keeps the first connection that comes up.
async fn dial_any(
    shared: &Shared,
    config: &quinn::ClientConfig,
    addresses: &[SocketAddr],
) -> Result<quinn::Connection> {
    let mut attempts = JoinSet::new();
    for &remote in addresses {
        let connecting = shared
            .endpoint
            .connect_with(config.clone(), remote, SERVER_NAME);
        attempts.spawn(async move {
            let connecting = connecting?;
            timeout(HANDSHAKE_TIMEOUT, connecting)
                .await
                .map_err(|_| anyhow!("no answer within {} s", HANDSHAKE_TIMEOUT.as_secs()))?
                .map_err(anyhow::Error::from)
        });
    }
    let mut last = anyhow!("no address to dial");
    while let Some(attempt) = attempts.join_next().await {
        match attempt {
            Ok(Ok(connection)) => {
                // The same device may answer at another of its addresses too: close those
                // connections as duplicates, which the other side passes over in silence.
                tokio::spawn(async move {
                    while let Some(attempt) = attempts.join_next().await {
                        if let Ok(Ok(extra)) = attempt {
                            extra.close(close::DUPLICATE, b"another address answered first");
                        }
                    }
                });
                return Ok(connection);
            }
            Ok(Err(err)) => last = err,
            Err(err) => last = err.into(),
        }
    }
    Err(last)
}

/// Whether the device dialed to pair rather than to link.
fn is_pairing(connection: &quinn::Connection) -> bool {
    connection
        .handshake_data()
        .and_then(|data| data.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|data| data.protocol)
        .is_some_and(|protocol| protocol == ALPN_PAIR)
}

/// Answers a pairing connection: one attempt per code, which the attempt spends, whatever its
/// outcome.
async fn answer_pairing(shared: &Shared, connection: quinn::Connection) {
    let remote = connection.remote_address();
    shared.admit_unknown.store(false, Ordering::SeqCst);
    let Some(window) = shared.window().take() else {
        connection.close(close::PAIRING_REFUSED, b"not pairing");
        return;
    };
    let result = timeout(
        PAIRING_TIMEOUT,
        pairing::respond(
            &connection,
            shared.me,
            &window.code,
            &window.about,
            &window.check,
        ),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow!("the other machine took too long")));
    match result {
        Ok((peer, about)) => {
            // The initiator closes once it has read the acceptance.
            let _ = timeout(Duration::from_secs(2), connection.closed()).await;
            shared.emit(NetEvent::Paired(Paired {
                peer,
                about,
                address: remote,
            }));
        }
        Err(err) => {
            connection.close(close::PAIRING_REFUSED, b"pairing failed");
            shared.emit(NetEvent::PairingFailed(format!("{err:#}")));
        }
    }
}

/// The fingerprint of the key the peer authenticated with.
pub(crate) fn peer_fingerprint(connection: &quinn::Connection) -> Option<Fingerprint> {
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
    // While pairing is open the handshake admits unknown keys; a link still needs a trusted one.
    if !shared.trust.contains(&peer) {
        connection.close(close::UNEXPECTED_PEER, b"not a paired device");
        bail!("{peer} is not a paired device");
    }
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
    let datagrams = tokio::spawn(accept_datagrams(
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
    datagrams.abort();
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

pub(crate) async fn read_frame(recv: &mut quinn::RecvStream, max: usize) -> Result<Vec<u8>> {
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

/// Passes on each datagram, which carries motion or scrolling. One that does not decode is
/// dropped, as a lost one would be: the link stays up.
async fn accept_datagrams(
    shared: Arc<Shared>,
    connection: quinn::Connection,
    peer: Fingerprint,
    id: usize,
) {
    while let Ok(datagram) = connection.read_datagram().await {
        if let Ok(message) = frame::decode_datagram(&datagram) {
            shared.emit(NetEvent::Message { peer, id, message });
        }
    }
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

#[cfg(test)]
mod refusal_tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::{Duration, Instant};

    use super::{REFUSALS_EVERY, REFUSALS_KEPT, Refusals};

    #[test]
    fn refusals_are_reported_once_a_while_per_address() {
        let mut refusals = Refusals::default();
        let start = Instant::now();
        let from = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9));
        assert!(refusals.note(from, start, "first".into()).is_some());
        for i in 1..=500 {
            assert!(
                refusals
                    .note(from, start + Duration::from_millis(i), "again".into())
                    .is_none()
            );
        }
        assert!(refusals.due(start + Duration::from_secs(1)).is_empty());
        let later = start + REFUSALS_EVERY + Duration::from_secs(1);
        assert_eq!(
            refusals.due(later),
            ["refused 500 more connection attempts from 10.0.0.9 in the last 10 min"]
        );
        assert!(refusals.note(from, later, "next".into()).is_some());

        // Many addresses: only so many are counted.
        let mut refusals = Refusals::default();
        let reported = (0..1000u32)
            .filter(|i| {
                refusals
                    .note(IpAddr::V4((*i).into()), start, String::new())
                    .is_some()
            })
            .count();
        assert_eq!(reported, REFUSALS_KEPT);
    }
}

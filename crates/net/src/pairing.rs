//! Pairing: two devices that do not trust each other yet prove, with SPAKE2, that both know the
//! code the user carried from one screen to the other, and so learn each other's keys.
//!
//! It runs on a QUIC connection of its own, with the ALPN `mkc-pair/0`, on mkc's usual port.
//! Neither device trusts the other's certificate yet, so the TLS handshake proves only that each
//! holds the key it presents. Each side's SPAKE2 confirmation then covers a TLS exporter value
//! and both keys' fingerprints. A device in the middle, holding two TLS connections of its own,
//! would need both connections' confirmations to match without knowing the code. It cannot, and
//! it gets one guess, because the responder closes pairing after any attempt that fails. The
//! messages are listed in [`mkc_proto::pairing`].

use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use mkc_proto::frame;
use mkc_proto::pairing::{About, MAX_PAIRING, PairMessage};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use spake2::{Ed25519Group, Identity as SpakeIdentity, Password, Spake2};

use crate::identity::Fingerprint;
use crate::network::{peer_fingerprint, read_frame};

/// How long a whole pairing exchange may take. Nobody types during it.
pub(crate) const PAIRING_TIMEOUT: Duration = Duration::from_secs(15);
/// The label of the TLS exporter value that binds the confirmations to the connection.
const EXPORTER_LABEL: &[u8] = b"EXPORTER-mkc-pair/0";
const INITIATOR: &[u8] = b"mkc-pair/0 initiator";
const RESPONDER: &[u8] = b"mkc-pair/0 responder";
/// What the initiator reports when the responder ends the exchange without confirming.
pub(crate) const NOT_CONFIRMED: &str = "the code was not right, or that machine stopped pairing";

/// A pairing code: six digits, shown on one machine and typed on the other.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingCode([u8; 6]);

impl PairingCode {
    /// A fresh code, each of the million equally likely.
    pub fn random() -> Result<Self> {
        let random = SystemRandom::new();
        loop {
            let mut bytes = [0u8; 4];
            random
                .fill(&mut bytes)
                .map_err(|_| anyhow!("the system's random numbers failed"))?;
            let value = u32::from_le_bytes(bytes);
            // The largest multiple of a million below 2^32; values above it would favour small
            // codes.
            if value < 4_294_000_000 {
                let digits = format!("{:06}", value % 1_000_000);
                return digits.parse();
            }
        }
    }

    /// The digits alone, as the other machine's `mkc pair` takes them.
    pub fn digits(&self) -> &str {
        std::str::from_utf8(&self.0).expect("a code holds ASCII digits")
    }
}

impl FromStr for PairingCode {
    type Err = anyhow::Error;

    /// Six digits, with any spaces or dashes between them.
    fn from_str(text: &str) -> Result<Self> {
        let digits: Vec<u8> = text.bytes().filter(|b| !matches!(b, b' ' | b'-')).collect();
        ensure!(
            digits.len() == 6 && digits.iter().all(u8::is_ascii_digit),
            "a pairing code is six digits, like 482 913"
        );
        Ok(Self(digits.try_into().expect("six digits")))
    }
}

impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let digits = self.digits();
        write!(f, "{} {}", &digits[..3], &digits[3..])
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(…)")
    }
}

/// A completed pairing: the other device's key, what it said about itself, and where it was.
#[derive(Debug, Clone)]
pub struct Paired {
    pub peer: Fingerprint,
    pub about: About,
    pub address: SocketAddr,
}

/// Decides whether the responder keeps a pairing the code proved, given the other device's key
/// and description: `Err` holds the reason to send back.
pub type Check = Box<dyn Fn(&Fingerprint, &About) -> Result<(), String> + Send + Sync>;

/// What both confirmations cover: a TLS exporter value, then both fingerprints, the
/// initiator's first.
fn binding(
    connection: &quinn::Connection,
    initiator: &Fingerprint,
    responder: &Fingerprint,
) -> Result<Vec<u8>> {
    let mut exported = [0u8; 32];
    connection
        .export_keying_material(&mut exported, EXPORTER_LABEL, b"")
        .map_err(|_| anyhow!("TLS could not export keying material"))?;
    let mut binding = exported.to_vec();
    binding.extend_from_slice(initiator.as_bytes());
    binding.extend_from_slice(responder.as_bytes());
    Ok(binding)
}

fn confirmation(key: &[u8], role: &[u8], binding: &[u8]) -> Vec<u8> {
    let mut context = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, key));
    context.update(role);
    context.update(binding);
    context.sign().as_ref().to_vec()
}

/// Checks a confirmation in constant time.
fn confirms(key: &[u8], role: &[u8], binding: &[u8], mac: &[u8]) -> bool {
    let mut message = role.to_vec();
    message.extend_from_slice(binding);
    hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, key), &message, mac).is_ok()
}

async fn send(stream: &mut quinn::SendStream, message: &PairMessage) -> Result<()> {
    stream
        .write_all(&frame::encode(message, MAX_PAIRING)?)
        .await?;
    Ok(())
}

async fn receive(stream: &mut quinn::RecvStream) -> Result<PairMessage> {
    let message: PairMessage = frame::decode(&read_frame(stream, MAX_PAIRING).await?)?;
    message
        .validate()
        .map_err(|err| anyhow!("the other device sent {err}"))?;
    Ok(message)
}

fn unexpected(message: &PairMessage) -> anyhow::Error {
    anyhow!("the other device broke the pairing protocol with {message:?}")
}

/// The initiator's side, on a pairing connection it dialed. `about` reaches the responder only
/// after the code checked out on both sides.
pub(crate) async fn initiate(
    connection: &quinn::Connection,
    me: Fingerprint,
    code: &PairingCode,
    about: &About,
) -> Result<(Fingerprint, About)> {
    let peer = peer_fingerprint(connection).context("the other device presented no usable key")?;
    let (mut out, mut inbox) = connection.open_bi().await?;
    let (spake, spake_out) = Spake2::<Ed25519Group>::start_a(
        &Password::new(code.digits().as_bytes()),
        &SpakeIdentity::new(INITIATOR),
        &SpakeIdentity::new(RESPONDER),
    );
    send(&mut out, &PairMessage::Spake(spake_out)).await?;
    let spake_in = match receive(&mut inbox).await? {
        PairMessage::Spake(message) => message,
        other => return Err(unexpected(&other)),
    };
    let key = spake
        .finish(&spake_in)
        .map_err(|_| anyhow!("the other device sent a bad SPAKE2 message"))?;
    let binding = binding(connection, &me, &peer)?;
    send(
        &mut out,
        &PairMessage::Confirm(confirmation(&key, INITIATOR, &binding)),
    )
    .await?;
    match receive(&mut inbox).await {
        Ok(PairMessage::Confirm(mac)) if confirms(&key, RESPONDER, &binding, &mac) => {}
        // A wrong code shows here: the responder closes rather than confirm.
        Ok(PairMessage::Confirm(_)) | Err(_) => bail!(NOT_CONFIRMED),
        Ok(other) => return Err(unexpected(&other)),
    }
    let theirs = match receive(&mut inbox).await? {
        PairMessage::About(theirs) => theirs,
        other => return Err(unexpected(&other)),
    };
    send(&mut out, &PairMessage::About(about.clone())).await?;
    match receive(&mut inbox).await? {
        PairMessage::Accepted => {}
        PairMessage::Refused(reason) => bail!("{} refused the pairing: {reason}", theirs.name),
        other => return Err(unexpected(&other)),
    }
    Ok((peer, theirs))
}

/// The responder's side, on a pairing connection it accepted while showing `code`.
pub(crate) async fn respond(
    connection: &quinn::Connection,
    me: Fingerprint,
    code: &PairingCode,
    about: &About,
    check: &Check,
) -> Result<(Fingerprint, About)> {
    let peer = peer_fingerprint(connection).context("the other device presented no usable key")?;
    let (mut out, mut inbox) = connection.accept_bi().await?;
    let spake_in = match receive(&mut inbox).await? {
        PairMessage::Spake(message) => message,
        other => return Err(unexpected(&other)),
    };
    let (spake, spake_out) = Spake2::<Ed25519Group>::start_b(
        &Password::new(code.digits().as_bytes()),
        &SpakeIdentity::new(INITIATOR),
        &SpakeIdentity::new(RESPONDER),
    );
    send(&mut out, &PairMessage::Spake(spake_out)).await?;
    let key = spake
        .finish(&spake_in)
        .map_err(|_| anyhow!("the other device sent a bad SPAKE2 message"))?;
    let binding = binding(connection, &peer, &me)?;
    match receive(&mut inbox).await? {
        PairMessage::Confirm(mac) if confirms(&key, INITIATOR, &binding, &mac) => {}
        PairMessage::Confirm(_) => bail!(
            "a device at {} tried a wrong code",
            connection.remote_address()
        ),
        other => return Err(unexpected(&other)),
    }
    send(
        &mut out,
        &PairMessage::Confirm(confirmation(&key, RESPONDER, &binding)),
    )
    .await?;
    send(&mut out, &PairMessage::About(about.clone())).await?;
    let theirs = match receive(&mut inbox).await? {
        PairMessage::About(theirs) => theirs,
        other => return Err(unexpected(&other)),
    };
    match check(&peer, &theirs) {
        Ok(()) => send(&mut out, &PairMessage::Accepted).await?,
        Err(reason) => {
            send(&mut out, &PairMessage::Refused(reason.clone())).await?;
            let _ = out.finish();
            // Give the refusal time to arrive before the caller closes the connection.
            let _ = tokio::time::timeout(Duration::from_secs(2), connection.closed()).await;
            bail!("refused to pair with {}: {reason}", theirs.name);
        }
    }
    let _ = out.finish();
    Ok((peer, theirs))
}

#[cfg(test)]
mod tests {
    use super::PairingCode;

    #[test]
    fn codes_are_six_digits_however_they_are_typed() {
        let code: PairingCode = "482 913".parse().unwrap();
        assert_eq!(code.digits(), "482913");
        assert_eq!(code.to_string(), "482 913");
        assert_eq!("482-913".parse::<PairingCode>().unwrap(), code);
        assert_eq!("482913".parse::<PairingCode>().unwrap(), code);
        for bad in ["48291", "4829130", "48291x", ""] {
            assert!(bad.parse::<PairingCode>().is_err(), "{bad:?}");
        }
        assert_eq!(format!("{code:?}"), "PairingCode(…)");
    }

    #[test]
    fn random_codes_vary() {
        let codes: std::collections::HashSet<String> = (0..20)
            .map(|_| PairingCode::random().unwrap().digits().to_owned())
            .collect();
        assert!(codes.len() > 15);
        assert!(codes.iter().all(|code| code.len() == 6));
    }
}

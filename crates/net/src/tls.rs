//! TLS for QUIC: TLS 1.3 only, both sides present certificates, and each side admits the other
//! only if the SHA-256 of its public key is one this device trusts. There is no trust on first
//! use, no certificate authority, no session resumption and no 0-RTT, because replayed key
//! events are dangerous.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use mkc_proto::message::ALPN;
use mkc_proto::pairing::ALPN_PAIR;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};

use crate::identity::{Fingerprint, Identity};

/// The peers this device accepts, by fingerprint. Clones share one set.
#[derive(Debug, Clone, Default)]
pub struct Trust(Arc<RwLock<HashSet<Fingerprint>>>);

impl Trust {
    pub fn new(peers: impl IntoIterator<Item = Fingerprint>) -> Self {
        Self(Arc::new(RwLock::new(peers.into_iter().collect())))
    }

    pub fn contains(&self, peer: &Fingerprint) -> bool {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(peer)
    }

    pub fn insert(&self, peer: Fingerprint) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(peer);
    }

    pub fn remove(&self, peer: &Fingerprint) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(peer);
    }
}

/// Checks a peer's certificate against [`Trust`], on both ends of the handshake.
#[derive(Debug)]
struct PinnedVerifier {
    trust: Trust,
    provider: Arc<CryptoProvider>,
    /// Admits any key while set: while this device pairs, or when it dials a device to pair
    /// with. Pairing then has to prove the key.
    admit_unknown: Option<Arc<AtomicBool>>,
}

impl PinnedVerifier {
    fn check(&self, certificate: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        let fingerprint = Fingerprint::of_certificate(certificate)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        let admitted = self
            .admit_unknown
            .as_ref()
            .is_some_and(|admit| admit.load(Ordering::SeqCst));
        if admitted || self.trust.contains(&fingerprint) {
            Ok(())
        } else {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn tls12_refused() -> rustls::Error {
    rustls::Error::General("mkc speaks TLS 1.3 only".into())
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _certificate: &CertificateDer<'_>,
        _signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes()
    }
}

impl ClientCertVerifier for PinnedVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _certificate: &CertificateDer<'_>,
        _signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes()
    }
}

fn verifier(
    trust: Trust,
    admit_unknown: Option<Arc<AtomicBool>>,
) -> (Arc<PinnedVerifier>, Arc<CryptoProvider>) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinnedVerifier {
        trust,
        provider: Arc::clone(&provider),
        admit_unknown,
    });
    (verifier, provider)
}

/// QUIC settings for every connection.
fn transport() -> Arc<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    transport
        .keep_alive_interval(Some(Duration::from_secs(1)))
        .max_idle_timeout(Some(
            quinn::IdleTimeout::try_from(Duration::from_secs(5)).expect("5 s is a valid timeout"),
        ))
        // The dialer opens the one control stream; clipboard transfers are unidirectional.
        .max_concurrent_bidi_streams(1u32.into())
        .max_concurrent_uni_streams(4u32.into())
        // Motion travels as datagrams to peers that announce `datagrams`. A small buffer drops
        // the oldest when the reader falls behind: a burst of stale motion is worth less than
        // the newest.
        .datagram_receive_buffer_size(Some(16 * 1024))
        .datagram_send_buffer_size(16 * 1024);
    Arc::new(transport)
}

/// The settings for accepting connections: links, and pairing while `admit_unknown` is set.
pub(crate) fn server_config(
    identity: &Identity,
    trust: Trust,
    admit_unknown: Arc<AtomicBool>,
) -> Result<quinn::ServerConfig> {
    let (verifier, provider) = verifier(trust, Some(admit_unknown));
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("choosing TLS 1.3")?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.certificate()], identity.key())
        .context("loading the device certificate")?;
    tls.alpn_protocols = vec![ALPN.to_vec(), ALPN_PAIR.to_vec()];
    tls.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    tls.send_tls13_tickets = 0;
    let crypto =
        quinn::crypto::rustls::QuicServerConfig::try_from(tls).context("preparing TLS for QUIC")?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(transport());
    // A handful of peers connect; a flood of handshakes waits its turn rather than piling up.
    config.max_incoming(64);
    Ok(config)
}

/// The settings for dialing peers.
pub(crate) fn client_config(identity: &Identity, trust: Trust) -> Result<quinn::ClientConfig> {
    dialing_config(identity, verifier(trust, None), ALPN)
}

/// The settings for dialing a device to pair with, whose key pairing has yet to prove.
pub(crate) fn pairing_client_config(identity: &Identity) -> Result<quinn::ClientConfig> {
    let admit = Arc::new(AtomicBool::new(true));
    dialing_config(identity, verifier(Trust::default(), Some(admit)), ALPN_PAIR)
}

fn dialing_config(
    identity: &Identity,
    (verifier, provider): (Arc<PinnedVerifier>, Arc<CryptoProvider>),
    alpn: &[u8],
) -> Result<quinn::ClientConfig> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("choosing TLS 1.3")?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.certificate()], identity.key())
        .context("loading the device certificate")?;
    tls.alpn_protocols = vec![alpn.to_vec()];
    tls.resumption = rustls::client::Resumption::disabled();
    tls.enable_early_data = false;
    let crypto =
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).context("preparing TLS for QUIC")?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport());
    Ok(config)
}

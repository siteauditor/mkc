//! Transport for mkc: QUIC through quinn, with a priority stream for keys, datagrams for motion
//! and bulk streams for clipboard data; mutual TLS pinned on each device key's SHA-256; a
//! TCP + TLS 1.3 fallback; pairing and discovery.
//!
//! Empty until phase 3, when protocol v0 runs over QUIC with fingerprints exchanged by the CLI.

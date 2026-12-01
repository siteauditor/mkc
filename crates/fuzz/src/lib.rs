//! Fuzz targets: each takes bytes that a peer, a machine on the network or another app could hand
//! mkc, and checks that mkc neither panics nor accepts what it cannot give back unchanged.
//!
//! - From peers: control messages, datagrams, transfers, and pairing messages, which arrive
//!   before the peer is trusted.
//! - From the network: the fingerprint in a multicast DNS announcement.
//! - From apps, or from peers through the clipboard: HTML in Windows' format, bitmaps, PNGs,
//!   text in any Unicode form, copied files as a peer bundles them, and Windows' and Linux'
//!   lists of copied files.
//!
//! `cargo +nightly fuzz run <target>` in `fuzz/` runs one under libFuzzer, guided by coverage.
//! The tests here run every target over seeds and a few thousand inputs made from them on each
//! build, with stable Rust.

use mkc_core::clipboard::{decode_text, hdrop, html, image, uris};
use mkc_net::Fingerprint;
use mkc_proto::frame;
use mkc_proto::pairing::{MAX_PAIRING, PairMessage};

/// The most an image target lets a decoder use. The agent allows more, but a fuzzer should look
/// for crashes, not for allocations it would grant anyway.
const IMAGE_LIMIT: usize = 1 << 22;

/// A fuzz target: it panics on whatever input shows a bug.
pub type Target = fn(&[u8]);

/// Every target, by the name `fuzz/` gives it.
pub const TARGETS: &[(&str, Target)] = &[
    ("message", message),
    ("datagram", datagram),
    ("transfer", transfer),
    ("pairing", pairing),
    ("fingerprint", fingerprint),
    ("html", windows_html),
    ("bitmap", bitmap),
    ("png", png),
    ("text", text),
    ("bundle", bundle),
    ("files", files),
];

/// A control-stream payload from a peer.
pub fn message(data: &[u8]) {
    if let Ok(message) = frame::decode_message(data) {
        let encoded = frame::encode_message(&message).expect("a decoded message encodes again");
        let again = frame::decode_message(&encoded[frame::HEADER..]).expect("and decodes again");
        assert_eq!(again, message);
    }
}

/// A datagram from a peer, which may carry only motion or scrolling.
pub fn datagram(data: &[u8]) {
    if let Ok(message) = frame::decode_datagram(data) {
        assert!(message.may_travel_as_datagram());
        let encoded = frame::encode_datagram(&message).expect("a decoded datagram encodes");
        assert_eq!(frame::decode_datagram(&encoded).ok(), Some(message));
    }
}

/// A bulk-stream payload from a peer, such as clipboard data.
pub fn transfer(data: &[u8]) {
    if let Ok(transfer) = frame::decode_transfer(data) {
        let encoded = frame::encode_transfer(&transfer).expect("a decoded transfer encodes again");
        let again = frame::decode_transfer(&encoded[frame::HEADER..]).expect("and decodes again");
        assert_eq!(again, transfer);
    }
}

/// A pairing payload from a machine not trusted yet.
pub fn pairing(data: &[u8]) {
    if let Ok(message) = frame::decode::<PairMessage>(data) {
        let checked = message.validate().is_ok();
        let encoded = frame::encode(&message, MAX_PAIRING).expect("a decoded message encodes");
        let again: PairMessage =
            frame::decode(&encoded[frame::HEADER..]).expect("and decodes again");
        assert_eq!(again, message);
        assert_eq!(again.validate().is_ok(), checked);
    }
}

/// A fingerprint, as a multicast DNS announcement or a user writes it.
pub fn fingerprint(data: &[u8]) {
    if let Ok(text) = std::str::from_utf8(data)
        && let Ok(fingerprint) = text.parse::<Fingerprint>()
    {
        let written = fingerprint.to_string();
        assert_eq!(written.parse::<Fingerprint>().ok(), Some(fingerprint));
    }
}

/// A block of Windows' "HTML Format", as any app may copy it; and any text, written in that
/// format and read back.
pub fn windows_html(data: &[u8]) {
    let _ = html::from_windows(data);
    if let Ok(text) = std::str::from_utf8(data) {
        let read = html::from_windows(&html::to_windows(text)).expect("mkc reads its own block");
        assert!(
            read.contains(text.trim_end_matches('\0')),
            "{text:?} came back as {read:?}"
        );
    }
}

/// A device-independent bitmap, as any app may copy it.
pub fn bitmap(data: &[u8]) {
    if let Ok(png) = image::dib_to_png(data) {
        image::decode_png(&png, IMAGE_LIMIT.max(data.len() * 2))
            .expect("mkc decodes the PNG it made");
    }
}

/// A PNG, as a peer or an app may hand it over.
pub fn png(data: &[u8]) {
    let _ = image::decode_png(data, IMAGE_LIMIT);
    if let Ok(dib) = image::png_to_dib(data, IMAGE_LIMIT) {
        image::dib_to_png(&dib).expect("mkc reads the bitmap it made");
    }
}

/// Text in whatever Unicode form a Linux app chose.
pub fn text(data: &[u8]) {
    let text = decode_text(data);
    assert!(!text.ends_with('\0'));
}

/// Copied files from a peer: a bundle mkc accepts has only paths it may write, and survives
/// being sent on.
pub fn bundle(data: &[u8]) {
    if let Ok(bundle) = mkc_proto::bundle::Bundle::decode(data) {
        for entry in &bundle.entries {
            assert!(!entry.path.starts_with('/') && !entry.path.contains('\\'));
            assert!(
                entry
                    .path
                    .split('/')
                    .all(|part| !part.is_empty() && part != "..")
            );
        }
        let again = mkc_proto::bundle::Bundle::decode(&bundle.encode()).expect("sent on");
        assert_eq!(again, bundle);
    }
}

/// Lists of copied files from apps: Windows' `CF_HDROP` and Linux' URI lists. What mkc reads
/// it can write back the same.
pub fn files(data: &[u8]) {
    if let Ok(paths) = hdrop::paths_text(data) {
        let text = String::from_utf8(paths).expect("paths are text");
        if !text.lines().any(str::is_empty) && !text.contains('\r') {
            let block = hdrop::from_paths_text(text.as_bytes());
            assert_eq!(
                hdrop::paths_text(&block).expect("read back"),
                text.as_bytes()
            );
        }
    }
    for mime_type in uris::TYPES {
        let paths = uris::paths_text(data);
        let held = uris::from_paths_text(mime_type, &paths);
        if !String::from_utf8_lossy(&paths).lines().any(str::is_empty) {
            assert_eq!(uris::paths_text(&held), paths, "{mime_type}");
        }
    }
}

#[cfg(test)]
mod tests;

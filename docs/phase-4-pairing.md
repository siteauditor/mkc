# Phase 4, milestone 2: pairing and discovery

Two machines now pair with a six-digit code, shown on one and typed on the other, instead of each
copying the other's fingerprint and address. Machines running mkc find each other on the local
network, so a paired machine stays reachable when the network gives it a new address. The device
key is sealed with DPAPI on Windows, and the settings, which list whom to trust, are private on
Linux.

## Using it

```sh
mkc pair                    # on one machine: shows a code, such as 482 913, for five minutes
mkc pair 482913             # on the other: finds the first, asks where its screen is, pairs
mkc pair 482913 --edge right --with desk --address 192.168.0.67   # all the choices given
mkc status                  # lists the machines running mkc nearby, and which are paired
```

Both machines need mkc running (`mkc install --user`, or `mkc run`). The machine that types the
code dials the one that shows it, so the code belongs on a machine that accepts incoming
connections.

## How it works

### Discovery

Each machine announces the DNS-SD service `_mkc._udp.local.` by multicast DNS, with TXT records
for its fingerprint, name and OS, and whether it shows a pairing code. The instance and host names
derive from the fingerprint (`mkc-` and 12 hex digits), so two machines with the same name never
clash. mkc runs its own responder (mdns-sd, in pure Rust), beside Avahi or Windows' own.

Nothing announced is trusted. When discovery sees a paired machine, its addresses go to that
peer's dial loop, which tries them and any address from the settings at once and keeps the first
connection that comes up. The TLS handshake, pinned on the fingerprint, still decides whom mkc
talks to.

### Pairing

Pairing runs on a QUIC connection of its own, with the ALPN `mkc-pair/0`, on mkc's usual port:
1. The machine typing the code (the initiator) dials the machine showing it (the responder).
   Neither trusts the other's key yet, so the TLS handshake proves only that each holds the key
   it presents. The responder admits unknown keys to the handshake only while it shows a code,
   and an unknown key still gets no link: links check trust again after the handshake.
2. Both run SPAKE2 on the Ed25519 group, with the code as the password.
3. Each sends an HMAC-SHA256 confirmation, keyed by SPAKE2's result, over a TLS exporter value and
   both fingerprints. The responder checks the initiator's before sending its own.
4. Only then do they describe themselves: name, OS and, from the initiator, the edge the
   responder should use, the opposite of the one its user chose. The responder checks that its
   settings have room, and accepts or refuses with a reason.

Why this resists a machine in the middle: to relay a pairing it would need two TLS connections
of its own, whose exporter values differ, so it cannot pass on the confirmations. It must make
its own, which needs the code. SPAKE2 lets it test one guess per attempt, and the responder
closes pairing after any attempt that fails. One guess in a million per code, with the code
gone after a failure, matches Bluetooth's passkey entry.

Each pairing ends with both machines starting over with the new settings, as `mkc peer add` does.
On GNOME 50 that means the input capture dialog again.

### Keys and settings at rest

- **Windows**: the device key is sealed with DPAPI for the user, with mkc's own entropy, in
  `%LOCALAPPDATA%\mkc\device-key.dpapi`. A copy of the file is useless to another account or
  PC. A key an earlier build stored unsealed is sealed on its first load, keeping its
  fingerprint, and the plain file is removed.
- **Linux**: the device key stays a file only its user can read (mode 0600, folder 0700). The
  settings file and its folder are now written the same way, and the agent tightens settings
  written before.

## Tests

- `crates/net/tests/pairing.rs`, over real QUIC on localhost:
  - the right code pairs both ways and is then spent;
  - a wrong code fails on both sides and spends the code;
  - a refusal reaches the initiator with its reason;
  - an unknown key gets no link while pairing is open.
- `crates/net/tests/discovery.rs` runs over real multicast, so it is ignored in CI. Run it with
  `cargo test -p mkc-net --test discovery -- --ignored`. On the Linux test machine two announcers
  found each other in under a second, and saw a pairing code open.
- DPAPI sealing, and moving an earlier plain key into the seal, are tested on CI's Windows
  runners.

## Findings

### A curve25519-dalek advisory that does not apply

cargo-deny flagged RUSTSEC-2026-0620 in curve25519-dalek 4.1.3, which spake2 0.4 uses: its
AVX-512 backend can compute scalar multiplications wrongly. In 4.1.3 that backend is compiled
only by a nightly compiler (the crate's build script sets `cfg(nightly)`), and mkc builds with
the stable toolchain pinned in `rust-toolchain.toml`. `deny.toml` ignores the advisory with that
reason, until spake2 moves to curve25519-dalek 5.1 or later.

### Dial loops outlived their session

Each session's dial loops kept running after a reload, failing against a closed endpoint every
ten seconds. They now stop when the session that wanted the link stops listening.

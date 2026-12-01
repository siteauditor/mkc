# Phase 4, milestone 2: pairing and discovery

Two machines now pair with a six-digit code, shown on one and typed on the other, instead of each
copying the other's fingerprint and address. Machines running mkc find each other on the local
network, so a paired machine stays reachable when the network gives it a new address. The device
key is sealed with DPAPI on Windows, and the settings, which list whom to trust, are private on
Linux.

## Results

Tested on 2026-12-01 between the two machines from phase 3: Ubuntu 26.04 with GNOME 50.1, and
Windows 11 build 26300.

| Goal | Result |
|---|---|
| Machines find each other on the local network | **Met.** Each found the other within about a second of starting, and Ubuntu's firewall (ufw) let multicast DNS through. |
| Two machines pair with a code, without copying fingerprints | **Met**, with the code shown on Windows and typed on Linux. Linux's firewall blocks incoming connections, so the code belongs on Windows there. |
| The Windows key is sealed at rest, and keeps its fingerprint | **Met.** The new build sealed the key on its first start; Linux, which accepts only that key, connected straight away. |
| The settings are private on Linux | **Met.** The agent changed the settings file from 0664 to 0600, and its folder from 0775 to 0700. |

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

### mkc on Windows quit after each pairing

A pairing makes mkc start over with the new settings *(since milestone 3, pairings apply live)*.
On Windows the next session began within a
second, but the old session's dial loops still held the endpoint, and with it UDP 24802, so the
new session could not listen and mkc quit. The user saw it as a fresh pairing code each time
they tried again. Linux was spared only because its next session waits for GNOME's dialog.
Before milestone 2 the dial loops never ended at all, so any reload had the same problem.

Closing the network now ends the dial loops at once, and a session waits until nothing holds the
old endpoint. A connection closed while still handshaking drains for a few seconds and keeps the
port that long, so the next session waits up to 10 s for the port. `crates/net/tests/restart.rs`
restarts a network on its port mid-dial; it failed with "address already in use" before the
fix. Two more changes came with it:
- A session that fails no longer ends mkc. Nothing restarts mkc on Windows, so it tries again
  itself after 10 s, then 30 s, and so on up to 5 minutes.
- Pairing again with a machine already paired the same way changes no settings, so mkc no longer
  starts over. On GNOME that spares the capture dialog.

### Two addresses, two connections

The Linux machine has two addresses on its network card, and announces both, so Windows dialed
both at once and both answered. The dialer keeps the first; it now closes the other as a
duplicate, which the receiving side passes over in silence instead of logging a failure.

### A curve25519-dalek advisory that does not apply

cargo-deny flagged RUSTSEC-2026-0620 in curve25519-dalek 4.1.3, which spake2 0.4 uses: its
AVX-512 backend can compute scalar multiplications wrongly. In 4.1.3 that backend is compiled
only by a nightly compiler (the crate's build script sets `cfg(nightly)`), and mkc builds with
the stable toolchain pinned in `rust-toolchain.toml`. `deny.toml` ignores the advisory with that
reason, until spake2 moves to curve25519-dalek 5.1 or later.

### Dial loops outlived their session

Each session's dial loops kept running after a reload, failing against a closed endpoint every
ten seconds. They now stop when the session that wanted the link stops listening.

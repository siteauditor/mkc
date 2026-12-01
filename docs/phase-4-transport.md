# Phase 4, milestone 6: transport

This milestone made mkc's network layer measurably sound and faster where networks are poor:
- everything mkc reads from outside is fuzzed;
- a harness measures input latency on networks that lose and delay packets;
- pointer motion travels as QUIC datagrams, so a lost packet no longer holds it back.

A TCP fallback for networks that block UDP is left for when someone needs one.

## Fuzzing

`crates/fuzz` holds a target for each parser of data from outside mkc:

| Target | What it reads | From |
|---|---|---|
| `message` | control-stream messages | peers |
| `datagram` | motion and scrolling as datagrams | peers |
| `transfer` | bulk transfers, such as clipboard data | peers |
| `pairing` | pairing messages | machines not trusted yet |
| `fingerprint` | a device key's fingerprint | multicast DNS announcements |
| `html` | Windows' "HTML Format" | any app, or a peer through the clipboard |
| `bitmap` | device-independent bitmaps | any app |
| `png` | PNG images | any app, or a peer |
| `text` | text in any Unicode form | any app |

- **What each target checks**: it must never panic. Whatever decodes must also encode and decode
  back to itself: messages, pairing messages and fingerprints, and mkc's own HTML block, bitmap
  and PNG.
- **On every build**: the tests run each target over its seeds and 4,000 inputs mutated from
  them, from a fixed random seed. This takes a fifth of a second on stable Rust.
- **With coverage**: `fuzz/` is cargo-fuzz's project, a workspace of its own, so the main build
  never needs nightly Rust.
  - To fuzz one target: `cargo +nightly fuzz run html` in `fuzz/`.
  - To write the seeds as its starting corpus first: `MKC_FUZZ_SEEDS=fuzz/corpus cargo test -p
    mkc-fuzz -- --ignored write_seeds`.
  - CI fuzzes every target for a minute on a pinned nightly, and keeps any failing input.
- **Bugs found**, both in the clipboard code of milestone 4, and both now tests:
  - **"HTML Format" header**: the reader kept reading header fields past the header. A copied
    block copied again, whose old header became text, had its offsets taken from that text. A
    header line that wasn't UTF-8 also lost the whole block. Each field now keeps its first
    value, and the header ends where the document begins.
  - **Wide bitmap masks**: a bitmap whose colour mask was wider than 24 bits overflowed while
    scaling. Debug builds panicked, and release builds read wrong colours. The scaling is now in
    64 bits.
- **Runs here**: after those fixes, two minutes of coverage-guided fuzzing per target found
  nothing more. That was about 62 million inputs across the first eight targets, and 5.8 million
  for `datagram` in a minute.

## The latency harness

`crates/agent/tests/latency.rs` runs two engines over real QUIC on one machine, through a relay
that drops, delays and reorders packets.
- **What it does**: it sends a motion every millisecond, with a keystroke every tenth, and times
  each motion from the sending engine to the receiving engine's injection.
- **Checks on every build**: every motion and keystroke arrives on a clean network, and
  keystrokes arrive complete and in order on a lossy one.
- **The report**: `cargo test --release -p mkc-agent --test latency -- --ignored --nocapture`.

Here, on 2026-12-01, with 2,000 motions per run:

| Network | Motion sent as | Delivered | Median | p90 | p99 | Worst |
|---|---|---|---|---|---|---|
| clean | stream | 100% | 0.1 ms | 0.1 ms | 0.2 ms | 0.4 ms |
| | datagrams | 100% | 0.1 ms | 0.1 ms | 0.2 ms | 0.6 ms |
| 1 ms each way | stream | 100% | 2.3 ms | 2.3 ms | 2.7 ms | 3.0 ms |
| | datagrams | 100% | 2.3 ms | 2.4 ms | 2.7 ms | 3.2 ms |
| Wi-Fi, 1% loss, 2–4 ms | stream | 100% | 4.6 ms | 5.7 ms | 13.6 ms | 15.9 ms |
| | datagrams | 98.9% | 4.5 ms | 4.7 ms | 5.8 ms | 6.3 ms |
| Wi-Fi, 5% loss, 2–5 ms | stream | 100% | 5.7 ms | 13.7 ms | 18.4 ms | 26.3 ms |
| | datagrams | 95.2% | 4.6 ms | 5.8 ms | 6.8 ms | 6.9 ms |
| poor, 10% loss, 10–20 ms | stream | 100% | 37.5 ms | 61.1 ms | 79.3 ms | 85.3 ms |
| | datagrams | 88.6% | 16.1 ms | 20.5 ms | 22.2 ms | 27.9 ms |

- **On the stream**: one lost packet holds back every motion behind it until QUIC resends it,
  about a round trip later.
- **Jitter**: on a reliable stream, packets that arrive out of order wait for the ones before
  them too.
- **Timer resolution**: the relay's delays round up to the timer's millisecond, which is why a
  1 ms network shows 2.3 ms.

## Motion as datagrams

- **The capability**: peers that both announce `datagrams` send motion and smooth scrolling as
  QUIC datagrams (RFC 9221).
  - A lost one is skipped rather than resent, so the pointer moves on with the next.
  - A datagram is the message alone, without a frame header. A peer accepts only motion and
    smooth scrolling that way, at most 64 bytes, and checks it as it would on the stream.
- **What stays on the stream**: keys, buttons, wheel notches, scrolling stops, crossings and
  heartbeats stay on the control stream, reliable and in order.
- **Buffers**: QUIC's datagram buffers are 16 KB each way. When the reader falls behind, the
  oldest datagrams go first: stale motion is worth less than the newest.
- **Fallbacks**: a peer without the capability, an older mkc, gets motion on the stream as
  before. So does anything QUIC cannot send as a datagram.
- **Ordering**: motion and keys are no longer strictly ordered with each other. A click can
  overtake the last few milliseconds of motion before it, which on a moving pointer lands it a
  few pixels earlier on its path.

## Not done

- **A TCP fallback**: mkc needs UDP. Every network it has run on allows UDP, but some office and
  hotel networks don't. A fallback would carry the same frames over TLS on TCP.

# Phase 3: v0.1, one mouse, keyboard and clipboard for two machines

Tested on 2026-11-30 between two physical machines on the same LAN, with network round trips of
0.4 to 4.3 ms:
- the Linux machine from phases 0 and 1: Ubuntu 26.04 with GNOME 50.1, and monitors of 1366×768 at
  (0, 312) and 2560×1080 at (1366, 0);
- the Windows 11 PC from phase 2: build 26300, with one 1920×1080 monitor at 100%. It stands to the
  right of the Linux screens.

## Results

| Exit criterion | Result |
|---|---|
| Linux↔Windows, Windows↔Windows and Linux↔Linux switch both ways, type, scroll and paste text | **Met for Linux↔Windows**, live, in both directions over several hours of use, including clipboard text of up to 2,033 characters. Windows↔Windows and Linux↔Linux need a second machine of each kind and are not tested yet. Each machine runs the same sender and receiver whatever its peer's OS, so those pairs reuse code this run exercised. |
| A cable pulled mid-keypress leaves no stuck key | **Met in an automated test**, not yet tried live. `crates/agent/tests/crossing.rs` runs two agents over real QUIC; the sender falls silent with Shift held, and the receiver releases it within about a second. |
| An unpaired peer is rejected before any message is parsed | **Met.** In `crates/net/tests/links.rs` the TLS handshake refuses an unknown key; the refusing side reports no link and reads no stream. |
| Each build runs from a fresh download with nothing installed first | **Met.** The Windows build ran straight from CI's download, and every release build imports only OS libraries. |

## How v0.1 works

- **Protocol v0** (`mkc-proto`): postcard messages behind a 4-byte length, each stream and message
  type with hard limits. A crossing sends `Enter` with a fresh epoch and the point along the edge
  as a fraction, so neither machine needs the other's resolution. Input messages carry the epoch,
  so input from an earlier crossing is dropped.
- **Transport** (`mkc-net`): QUIC through quinn on rustls with ring, TLS 1.3 only. Both sides
  present Ed25519 keys, and each admits the other only if the SHA-256 of its public key is
  trusted. There is no resumption and no 0-RTT. Keys and crossings share one control stream, and
  each clipboard transfer gets a stream of its own.
- **Switching** (`mkc-agent`): the receiving machine places the pointer itself and says when it
  pushes back out. Both sides send heartbeats every 250 ms during a crossing.
  - A receiver releases everything after 1 s of silence.
  - A sender takes its pointer back after 1.5 s of silence.
  - Left Ctrl, Shift, Alt and Meta held together bring the pointer home.
  - Touching the controlled machine's own mouse hands control back to it.
- **Desktops**:
  - Windows: hooks, `SendInput` and the clipboard listener on high-priority threads.
  - Linux: RemoteDesktop with absolute libei motion inside the compositor's regions, InputCapture
    barriers on the edges that lead to peers, and the Clipboard portal.

## Findings

### Crossings bounced straight back

The receiver landed the pointer one pixel inside the edge, and the small rebound of a hand coming
to rest sent it back within about 10 ms. Linux to Windows then looped through capture starts and
stops, which felt like freezing. Pushes back against the entry edge are now ignored for 150 ms
after a crossing arrives, and an edge ignores the pointer for 150 ms after it comes back.

### Windows saw the push past an edge only by luck

A low-level mouse hook sees where a move would take the cursor before Windows clips it to the
screen, so a push past the left edge reports x < 0. The phase 2 edge check recognised only a
point exactly on the edge pixel. The push went unnoticed until a later move happened to land
exactly on x = 0, as the hand slowed or drifted vertically, so every crossing from Windows
stalled briefly. lan-mouse's Windows capture tests the same way: "was within bounds, but is not
anymore".

The hook now takes the cursor's real position from `GetCursorPos` and runs each move through
`Desktop::travel`, as the receivers do. A move past a watched edge crosses at once, and a move
that merely reaches the edge pixel does not. The desktop test `a_push_past_an_edge_crosses_at_once`
confirms it on both Windows runners. A clipped position would have made it fail.

### Waiting on the portal held up the pointer

Disarming GNOME's barriers when a crossing arrives is a round trip through the portal to the
compositor, and the pointer waited behind it. Barriers are now armed and disarmed beside the
command queue, and the pointer is placed first. GNOME also delivers captured input before the
portal announces the capture; mkc keeps it and sends it after the crossing instead of dropping
it.

### Windows throttles background processes

Windows 11 runs background processes on throttled, efficiency-first threads, and mkc runs in the
background by design. mkc opts out of power throttling and runs above normal priority. The hook
thread runs at time-critical priority, because Windows holds all input until a hook returns, and
the injection threads run at highest. Motion that queues up while an earlier event is being
injected becomes one move, so injection catches up rather than falling behind.

### Local input takes over

When someone uses the controlled machine's own mouse, it takes control back and the controller's
pointer returns to where it left. Windows sees its own mouse through the hooks' `Controlled`
mode. No portal reports input on Linux, so mkc asks GNOME's idle monitor for input newer than its
own last injection, which covers the Linux keyboard as well as the mouse.

### Networks and builds

- **Firewall:** ufw blocks incoming connections on the Linux machine, so it dials the Windows PC.
  One side's address is enough, and the other waits to be reached.
- **Windows ARM:** ring compiles C for the Windows targets. cargo-xwin needs the unversioned
  `llvm-ar`, and for Windows on ARM it needs clang mode, because ring's build script switches
  away from clang-cl there.
- **Linux backend:** libei's Rust bindings are not `Send`, so the Linux backend runs on a thread
  of its own, with a single-threaded runtime.

## Using it

```sh
mkc id                                   # this machine's key, and how to pair with it
mkc peer add desk --fingerprint SHA256:… --edge left --address 192.168.1.30
mkc run                                  # add --receive-only on a machine that never sends
```

`--edge` names the edge of this machine's desktop that leads to the peer. Settings live in
`~/.config/mkc/config.toml` (`%APPDATA%\mkc` on Windows), and the device key in
`~/.local/state/mkc` (`%LOCALAPPDATA%\mkc`).

## Limits of v0.1

- GNOME 50 asks for capture consent at every start, because it offers InputCapture version 1;
  GNOME 51's version 2 remembers the grant.
- Display scaling is not accounted for: motion passes pixel for pixel, and monitors report a scale
  of 1.
- One peer per edge, and the pointer cannot pass through one peer to reach a third machine.
- Pairing means copying fingerprints. Trusted keys sit in the settings file, and the Windows key
  is protected by the profile's permissions alone, not DPAPI.
- IPv4 only, with no discovery.
- On Linux, taking control back by local input needs GNOME's idle monitor. On Windows, only the
  mouse takes control back.
- Lock keys follow the sender only onto a Windows receiver.
- mkc runs in a terminal; starting at login comes with `install --user`.

## Open items

- The pulled-cable test, live.
- Windows↔Windows and Linux↔Linux, with a second machine or a VM as the receiving side.
- The release keys and taking control back by Windows' own mouse, live.
- AltGr on a layout that has it, from phase 2.

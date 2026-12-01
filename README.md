# mkc

Share one mouse, keyboard and clipboard across machines: Windows↔Linux, Linux↔Linux and
Windows↔Windows.

**Status: v0.1, plus everyday use.** Two machines share one mouse, keyboard and clipboard over
QUIC with pinned device keys, tested live between Linux (GNOME 50) and Windows 11; see
[the phase 3 findings](docs/phase-3-v0.1.md). mkc runs in the background from sign-in, with a
tray icon, and machines pair with a six-digit code and find each other on the network by
themselves; see [phase 4, milestone 1](docs/phase-4-everyday-use.md) and
[milestone 2](docs/phase-4-pairing.md). A settings window arranges the machines by dragging; see
[milestone 3](docs/phase-4-settings-window.md). The clipboard carries formatted text and images
as well as text, and a copy moves only when it is pasted; see
[milestone 4](docs/phase-4-clipboard.md). On Windows, `mkc install --system` runs mkc as a
service, which also reaches the lock screen, the sign-in screen and admin prompts; see
[milestone 5](docs/phase-4-system-service.md). Every parser of outside data is fuzzed, and pointer
motion travels as QUIC datagrams, which halves its worst delays on lossy Wi-Fi; see
[milestone 6](docs/phase-4-transport.md). Besides GNOME and KDE, Linux X11 desktops and wlroots
compositors such as Sway and Hyprland work too; see [milestone 7](docs/phase-4-linux-desktops.md). The platform layers behind it are described in [the phase 1 findings](docs/phase-1-linux-portals.md) for the GNOME and KDE
portals and [the phase 2 findings](docs/phase-2-windows.md) for Windows.

## Design in brief

- **One self-contained executable per OS and CPU.** Users install nothing first: no runtime,
  framework or library. Installers and packages are optional wrappers.
- **Keys travel by physical position** as USB HID usages, which map one-to-one onto Windows scan
  codes, Linux evdev codes, XKB keycodes and W3C `code` names. The tables are generated from
  Chromium's `dom_code_data.inc`.
- **Rust throughout**, with per-OS backends behind traits: desktop portals and libei on GNOME and
  KDE, wlroots protocols, X11 and an optional uinput mode on Linux; hooks, Raw Input and
  `SendInput` on Windows.
- **QUIC with mutual TLS pinned on each device's key**: keystrokes never queue behind clipboard
  data, and an unpaired peer is rejected before any message is parsed.
- **Pairing by code**: a six-digit code shown on one machine and typed on the other proves both
  keys with SPAKE2, so nobody copies fingerprints. Machines find each other by multicast DNS.

## Workspace

| Crate | Path | Role |
|---|---|---|
| `mkc-proto` | `crates/proto` | The HID-usage key spine, and protocol v0's messages and framing |
| `mkc-core` | `crates/core` | Platform-neutral pieces: the input event model, desktop geometry, clipboard format conversions and the probe report |
| `mkc-net` | `crates/net` | QUIC with pinned mutual TLS, device keys and links, pairing codes, and discovery |
| `mkc-platform-linux` | `crates/platform-linux` | Portals and libei (phase 1), X11 and wlroots (phase 4), the Linux probe |
| `mkc-platform-windows` | `crates/platform-windows` | Low-level hooks, `SendInput` and the clipboard listener (phase 2); Raw Input later; the Windows probe |
| `mkc-agent` | `crates/agent` | The per-session agent: settings, the switching engine, each desktop's backend, the tray icon, the log, and the local channel the CLI reaches it by |
| `mkc-ui` | `crates/ui` | The settings window, in Slint, which talks to the running agent |
| `mkc-fuzz` | `crates/fuzz` | Fuzz targets for every parser of outside data, run briefly by the tests and under libFuzzer from `fuzz/` |
| `mkc-cli` | `crates/cli` | The `mkc` executable |
| `xtask` | `xtask` | Developer tasks: `cargo xtask gen-keys`, `check-imports` and `dist` |

## Try it

On each machine, install mkc for your user. That needs no administrator rights: it copies mkc to
a fixed place, starts it at every sign-in and starts it now. Then pair the machines: run
`mkc pair` on one, and type the code it shows on the other.

```sh
mkc install --user          # then `mkc` is on PATH (on Windows, in new terminals)
mkc pair                    # on one machine: shows a code, such as 482 913
mkc pair 482913             # on the other: asks where the first machine's screen is
mkc status                  # the pointer, the peers, and other machines nearby
```

The machines find each other on the local network by themselves, wherever it puts them. Show
the code on a machine that accepts incoming connections: if one has a firewall that blocks them,
such as ufw on Ubuntu, show it on the other one. Where multicast does not get through, the
second `mkc pair` takes the first machine's address with `--address`. A code works once, within
five minutes.

To trust a machine by hand instead, `mkc id` prints this machine's key and the
`mkc peer add … --fingerprint … --edge … --address …` command to run on the other machine.

To bring the pointer home, hold left Ctrl, Shift, Alt and Windows (Super) together, or use the
controlled machine's own mouse.

mkc's icon shows its state: grey with no peer connected, green when connected, and blue while a
pointer is on another machine. Click it for the state in words, the settings window, or to quit.
On Windows the icon is in the notification area, perhaps behind the **^**. GNOME shows it only with an AppIndicator
extension, which Ubuntu includes.

| Command | What it does |
|---|---|
| `mkc settings` | Open the settings window, which the tray menu's Settings… opens too |
| `mkc status` | Show what the running mkc is doing |
| `mkc clipboard [on\|off] [--max-mb N]` | Show or change how this machine shares the clipboard |
| `mkc install --system` | Windows, as an administrator: run mkc as a service, which also reaches the lock screen and admin prompts |
| `mkc uninstall --system` | Remove that service, keeping its settings |
| `mkc stop`, `mkc start` | Stop mkc, and start it again |
| `mkc run` | Run mkc in this terminal until Ctrl+C, instead of in the background |
| `mkc uninstall --user` | Undo `install`, keeping the settings and this machine's key |

The background mkc logs to `~/.local/state/mkc/agent.log` on Linux and
`%LOCALAPPDATA%\mkc\agent.log` on Windows. Give `install` or `run` the option `--receive-only` on a
machine that should only be controlled: it never captures input there, and on GNOME it skips the
capture consent dialog.

On GNOME, mkc's first start asks to allow remote control. GNOME 50 also asks to allow input
capture at every start. On Windows, allow mkc on private networks when the firewall asks.

### Diagnostics and experiments

```sh
cargo run -p mkc-cli -- probe          # add --json for machine-readable output
```

On Linux the probe reports the session, the portal versions and capabilities, the compositor's
Wayland protocols and access to `/dev/uinput`. On Windows it reports the build, the session,
integrity level and input desktop, and each monitor's DPI.

On a GNOME or KDE desktop, `mkc spike` exercises the portals by hand. The portals accept mkc's app
ID only once its desktop entry exists, so write that first:

```sh
mkc spike desktop-entry          # ~/.local/share/applications/io.github.siteauditor.mkc.desktop
mkc spike inject                 # pointer square and two Mute taps; consent on the first run only
mkc spike capture --edge right   # push into the edge; mkc holds input for 5 s, then releases it
mkc spike capture --self-test    # the same, with injected motion doing the pushing
mkc spike clipboard write "hi"   # offer text; `mkc spike clipboard read` reads the selection
mkc spike forget                 # delete stored restore tokens
```

On Windows, `mkc spike` exercises the hooks, `SendInput` and the clipboard:

```powershell
mkc spike inject                 # pointer square and two Mute taps
mkc spike mirror                 # 20 s of your own input through the hooks and back out
mkc spike edge --edge right      # cross into a simulated machine; move back or press Escape
mkc spike clipboard watch        # report clipboard changes, telling mkc's own from other apps'
mkc spike clipboard write "hi"   # `mkc spike clipboard read` prints the clipboard's text
```

## Build from source

Prerequisites, shown for Ubuntu:

```sh
sudo apt install build-essential clang lld llvm
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh   # rust-toolchain.toml pins Rust 1.100
cargo install --locked cargo-zigbuild@0.24.1 cargo-xwin@0.24.2 cargo-deny@0.22.2
```

Linux release builds also need [Zig 0.17](https://ziglang.org/download/) on `PATH`.

Everyday commands:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo xwin clippy --target x86_64-pc-windows-msvc --workspace --all-targets -- -D warnings
XWIN_CROSS_COMPILER=clang cargo xwin clippy --target aarch64-pc-windows-msvc --workspace --all-targets -- -D warnings
cargo deny check
```

Release executables for all four targets, written to `target/dist/`:

```sh
cargo xtask dist                                   # or: --target aarch64-pc-windows-msvc
```

On first use, `cargo xwin` downloads Microsoft's C runtime and Windows SDK, and using it means
accepting [Microsoft's license](https://go.microsoft.com/fwlink/?LinkId=2086102) for them.

## Self-contained by construction

- **Windows:** `.cargo/config.toml` links the C runtime statically (`+crt-static`), so each `.exe`
  imports only Windows' own DLLs and needs no Visual C++ redistributable.
- **Linux:** release builds link against glibc 2.28 through cargo-zigbuild, so they run on RHEL 8,
  Debian 10 and anything newer, and need no other library.
- **Enforced:** `cargo xtask dist` fails if a release executable imports anything else (run
  `cargo xtask check-imports <file>` on any binary), and `deny.toml` bans crates that link system
  C libraries, such as GTK, libappindicator, libxkbcommon and OpenSSL.

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.

The key tables in `crates/proto/src/keys/generated.rs` derive from Chromium's
`dom_code_data.inc`, which is under the BSD-3-Clause license; see [`third_party/chromium`](third_party/chromium).

The settings window is made with [Slint](https://slint.dev), which mkc's release builds include
under the
[Slint Royalty-free Desktop, Mobile, and Web Applications License](https://github.com/slint-ui/slint/blob/master/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md).
That license asks for Slint's About panel in the app; it is on the window's About tab.

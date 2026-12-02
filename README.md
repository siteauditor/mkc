# mkc

Share one mouse, keyboard and clipboard between machines: Windows↔Linux, Linux↔Linux and
Windows↔Windows. Move the pointer past the edge of one screen and it carries on onto the next
machine, with the keyboard; copy on one machine and paste on the other.

mkc is one self-contained file per OS and CPU: nothing else to install.

## Install

Download the file for each machine from the latest release:

| Machine | File |
|---|---|
| Windows on a usual PC | `mkc-<version>-x86_64-pc-windows-msvc.exe` |
| Windows on ARM | `mkc-<version>-aarch64-pc-windows-msvc.exe` |
| Linux on a usual PC | `mkc-<version>-x86_64-unknown-linux-gnu` |
| Linux on ARM, such as a Raspberry Pi 4 or 5 | `mkc-<version>-aarch64-unknown-linux-gnu` |

Then install it for your user, which needs no administrator rights. It copies mkc to a fixed
place, starts it at every sign-in, starts it now, and adds mkc to the app menu and the Start menu.

```sh
# Linux, in the folder you downloaded it to:
chmod +x mkc-*-linux-gnu
./mkc-*-linux-gnu install
```

```powershell
# Windows, in PowerShell, in the folder you downloaded it to:
.\mkc-1.0.0-x86_64-pc-windows-msvc.exe install
```

On Windows you can also double-click the file: that opens mkc's settings window, whose Start
button runs it until you install it. Once installed, mkc is listed among Windows' installed apps,
which can remove it.

Each release also has:

- **`.deb` and `.rpm` packages** for Debian, Ubuntu, Fedora and their kin, which put mkc in
  `/usr/bin` with its app menu entry. `mkc install` then starts that copy at sign-in, and the
  package manager's updates reach it.
- **`SHA256SUMS`**, to check what you downloaded: `sha256sum --check --ignore-missing SHA256SUMS`
  on Linux, or `Get-FileHash` in PowerShell.
- **`THIRD-PARTY-LICENSES.txt`**, the licenses of the code of others built into mkc.

What to allow when asked:

- **Windows:** when the firewall asks whether mkc may use the network, allow it on private
  networks. Without that, other machines cannot reach this one.
- **GNOME:** allow mkc to control this machine, and, the first time a machine is paired, to
  capture input. GNOME 50 asks the second question at each sign-in; GNOME 51 and recent KDE only
  once.

## Get started

Pair the machines: one shows a six-digit code, and you type it on the other. Use the settings
window's **Pair** tab on each, or the commands:

```sh
mkc pair             # on one machine: shows a code, such as 482 913
mkc pair 482913      # on the other: type that code, and say where the first machine's screen is
```

Then move the pointer past that edge of the screen. To bring it back, move it back across the
edge, touch the other machine's own mouse, or hold **left Ctrl+Shift+Alt+Win** (Super on Linux).

Show the code on the machine whose firewall lets mkc in, on UDP port 24802; see
[Troubleshooting](#troubleshooting). A code works once, for five minutes.

## Everyday use

mkc's icon shows its state, by its shape as well as its colour:

| Icon | State |
|---|---|
| Two screens, grey | No paired machine is connected |
| Two screens joined, green | Connected; the pointer is here |
| An arrow between the screens, blue | The pointer is on another machine, or another machine's is here |
| Three dots, grey | Starting: the desktop may be asking for permission |
| An exclamation mark, orange | mkc stopped working; the settings window says why |

Click the icon for the settings window; its menu, on the other button, can also keep the pointer
on this screen, or quit mkc until the next sign-in. On Windows the icon is in the notification
area, perhaps behind the **^**. Stock GNOME shows no tray icons without an AppIndicator extension,
which Ubuntu includes; mkc works the same without it.

The settings window:

- **Screens:** drag each machine to the side of this screen where it stands, or select it and use
  the arrow keys. The other machine follows by itself. Keep the pointer on this screen here too.
- **Machines:** the paired machines, whether each is connected, and why not; move, line up, switch
  to or forget each one.
- **Pair:** show a code, or type one shown elsewhere, by machine or by address.
- **Clipboard:** share it or not, and the largest copy. Copied text, formatted text, images and
  files all travel; a copy moves only when it is pasted.
- **This machine:** its name, the keys that bring the pointer back, hotkeys, corners kept from
  crossing, a push needed before crossing, locking screens together, and finding machines on the
  network.

| Command | What it does |
|---|---|
| `mkc status` | What mkc is doing, and anything that does not work |
| `mkc settings` | Open the settings window |
| `mkc pair`, `mkc pair CODE` | Pair with another machine |
| `mkc peer list` | The paired machines, where each sits, and whether it is connected |
| `mkc peer move NAME --edge right` | Move a machine to another side of this screen |
| `mkc peer align NAME --to start` | Line up screens of different sizes: `stretch`, `start`, `center` or `end` |
| `mkc peer remove NAME` | Forget a machine |
| `mkc switch NAME` | Send the pointer to a machine at once (not on GNOME or KDE) |
| `mkc lock [on\|off]` | Keep the pointer on this screen, or let it cross again |
| `mkc hotkey next ControlLeft ShiftLeft F11` | Set a hotkey: `lock`, `next`, or a machine's name; no keys clears it |
| `mkc switching --corner 30 --delay 300` | Keep corners from crossing; need a push before crossing |
| `mkc clipboard [on\|off] [--max-mb N]` | Show or change clipboard sharing |
| `mkc rename NAME` | Rename this machine |
| `mkc log` | Where the log is, and its latest lines |
| `mkc stop`, `mkc start` | Stop mkc until the next sign-in, and start it again |
| `mkc reload` | Apply the settings file after editing it, or try again now after a problem |
| `mkc install --system` | Windows, as an administrator: run mkc as a service, which also works at the sign-in screen, the lock screen and admin prompts |
| `mkc uninstall` | Stop starting mkc at sign-in, keeping its settings and key (`--system` for the service) |

Give `install` the option `--receive-only` on a machine that should only be controlled: it never
captures input there, and on GNOME it skips the input-capture question.

### Hotkeys

A hotkey works wherever the keyboard's focus is, also while the pointer is on another machine:

- **lock** keeps the pointer on this screen, or lets it cross again;
- **next** sends the pointer to the next paired machine, and from the last one back here;
- a machine's own hotkey sends the pointer straight there.

Set them in the settings window or with `mkc hotkey`. GNOME and KDE ask once to allow mkc's
shortcuts, and list them in their keyboard settings, where they can be changed. There the pointer
leaves this screen only at an edge: a hotkey moves it on from another machine, or brings it back,
but does not send it away from here. Sway and other wlroots compositors give apps no global
shortcuts: bind keys to `mkc lock` and `mkc switch NAME` in the compositor's configuration
instead.

### Machines that are not side by side

Each machine takes one paired machine per side of its screens. With three in a row, left to
right, the middle machine passes the pointer on: from the left one, the pointer crosses the
middle one and goes on to the right one, and back the same way. Only the middle machine needs to
be paired with both.

The clipboard travels only between machines paired with each other. To share it between the
outer two as well, pair them on a free side, such as the top; `mkc switch` or **Switch to it** in
the settings window then reaches the far one directly.

### Copied files

Files and folders copied in a file manager are pasted on the other machine as copies, with
everything the folders hold. They travel as one copy, so together they must fit within the
clipboard's largest copy, 64 MB at most. Until they are pasted, they wait in a folder of mkc's:
`~/.cache/mkc/files` on Linux, `%LOCALAPPDATA%\mkc\files` on Windows. Folders there are
removed a day later. Links in copied folders are left out.

## Troubleshooting

`mkc status` names what does not work, and `mkc log` shows the log.

**The other machine shows up, but pairing or connecting fails.** Its firewall keeps mkc out. mkc
uses UDP port 24802, and finds machines with multicast DNS on UDP port 5353.

- Ubuntu, with ufw: `sudo ufw allow 24802/udp` and `sudo ufw allow 5353/udp`.
- Fedora and others with firewalld: `sudo firewall-cmd --permanent --add-port=24802/udp
  --add-service=mdns && sudo firewall-cmd --reload`.
- Windows: allow mkc on private networks. A network Windows calls **public** lets nothing in,
  and mkc keeps quiet there: in Windows' Settings, under **Network & internet**, open the network
  and choose **Private network**. If you clicked Cancel when the firewall asked, open **Windows
  Defender Firewall → Allow an app through firewall** and tick mkc for private networks.

Or show the pairing code on the other machine instead.

**No machine shows up.** Both must be on the same network, which must let multicast through:
guest Wi-Fi and VPNs often do not. Pair by address instead: the settings window's Pair tab has an
**Address** field, and the command takes `mkc pair 482913 --address 192.168.1.20`.

**The pointer never crosses.**

- `mkc status` says whether the desktop refused input capture. On GNOME, allow it when asked:
  `mkc stop`, then `mkc start`, asks again.
- The pointer must be pushed past an outer edge of the screens, on the side the other machine
  sits on; the settings window's Screens tab shows which.
- With **corners kept from crossing** or a **push needed**, cross away from the corners and hold
  the push.

**mkc stopped working, and the dialog asking for permission comes back.** If you clicked Cancel
when GNOME asked to let mkc control this machine, mkc waits rather than asking again: use **Try
again** in the settings window, or `mkc reload`, and choose Allow.

**On GNOME, mkc stops after the screen locks, and waits.** GNOME ends mkc's session when the
screen locks. mkc starts again a few seconds after the screen is unlocked, which on GNOME asks
for permission once more: choose Allow, and look behind other windows if no question shows. If
the desktop never answers, mkc closes the question after two minutes and asks again; `mkc reload`
asks at once.

**Keys seem stuck on the other machine.** Press and release them there. mkc releases every key
when the pointer comes back, when the connection drops, and on Windows when the lock screen or an
admin prompt takes the keyboard.

**`mkc: command not found` on Linux right after installing.** `~/.local/bin` joins your PATH when
you next sign in. Meanwhile run `~/.local/bin/mkc`.

**Sway, Hyprland, i3, niri or river: mkc does not start at sign-in.** These start programs from
their own configuration, which `mkc install` says how to add to.

**Where things are:**

| | Linux | Windows | Windows service |
|---|---|---|---|
| Settings | `~/.config/mkc/config.toml` | `%APPDATA%\mkc\config.toml` | `%ProgramData%\mkc\config.toml` |
| Key | `~/.local/state/mkc/device-key.der` | `%LOCALAPPDATA%\mkc\device-key.dpapi` | `%ProgramData%\mkc\device-key.dpapi` |
| Log | `~/.local/state/mkc/agent.log`, and `journalctl --user -u mkc` | `%LOCALAPPDATA%\mkc\agent.log` | `%ProgramData%\mkc\agent.log` and `service.log` |

To update mkc, run the new file's `install` again: settings, key and pairings stay.

## The settings file

mkc keeps its settings in `config.toml`, which pairing, the settings window and the commands
write. After changing it by hand, `mkc reload` applies it; mistakes are reported with their line,
and mkc keeps the settings in use meanwhile.

```toml
name = "Desk PC"                 # how other machines see this one
port = 24802                     # UDP
release_keys = ["ControlLeft", "ShiftLeft", "AltLeft", "MetaLeft"]
discovery = true                 # announce and find machines on the local network

[clipboard]
share = true
max_mb = 32                      # 1 to 64

[switching]
corner = 0                       # pixels at each end of an edge that never cross
delay_ms = 0                     # how long to push against an edge before crossing
lock_together = false            # lock this screen when a paired machine locks its own

[hotkeys]
lock = ["ScrollLock"]            # keep the pointer here, or let it cross again
next = ["ControlLeft", "ShiftLeft", "F11"]  # on to the next machine

[[peer]]
name = "laptop"
fingerprint = "SHA256:…"         # its key, as `mkc id` prints it
edge = "right"                   # left, right, top or bottom
address = "192.168.1.20"         # optional; mkc finds it by itself on the local network
align = "center"                 # optional: stretch, start, center or end
hotkey = ["ControlLeft", "ShiftLeft", "F12"]  # optional: send the pointer here
```

Key names are W3C `code` names, such as `ControlRight`, `KeyQ`, `ScrollLock` or `F12`.

## Known limits

- Each machine takes one paired machine per side of its screens: four at most. Machines beyond
  are reached through the ones between.
- On GNOME and KDE the pointer leaves only at an edge, so `mkc switch` does not work there, and
  hotkeys send it on only once it is on another machine.
- Sway and other wlroots compositors have no global shortcuts for apps.
- On wlroots compositors, touching this machine's own mouse takes control back only where the
  compositor reports idleness; the release keys always work.
- GNOME 50 asks to allow input capture at each sign-in; GNOME 51 and recent KDE remember it.
- Copied files travel only within the clipboard's largest copy, 64 MB at most, and are pasted
  as copies, never moved.
- mkc speaks IPv4 on the local network.
- Windows releases are not signed yet, so Windows may warn when they are first run.
- mkc is not in winget or on Flathub yet; the release files are ready for winget.

## How it was built

The documents in `docs/` describe each step, with what was found and tested:
[phase 1, the Linux portals](docs/phase-1-linux-portals.md);
[phase 2, Windows](docs/phase-2-windows.md);
[phase 3, v0.1](docs/phase-3-v0.1.md); and phase 4:
[everyday use](docs/phase-4-everyday-use.md), [pairing](docs/phase-4-pairing.md),
[the settings window](docs/phase-4-settings-window.md), [the clipboard](docs/phase-4-clipboard.md),
[the Windows service](docs/phase-4-system-service.md), [the transport](docs/phase-4-transport.md),
[more Linux desktops](docs/phase-4-linux-desktops.md),
[the review fixes](docs/phase-4-review-fixes.md),
[hotkeys, relaying and copied files](docs/phase-4-hotkeys-relay-files.md) and
[releases](docs/phase-4-releases.md).

## Design in brief

- **One self-contained executable per OS and CPU.** Users install nothing first: no runtime,
  framework or library. Installers and packages are optional wrappers.
- **Keys travel by physical position** as USB HID usages, which map one-to-one onto Windows scan
  codes, Linux evdev codes, XKB keycodes and W3C `code` names. The tables are generated from
  Chromium's `dom_code_data.inc`.
- **Rust throughout**, with per-OS backends behind traits: desktop portals and libei on GNOME and
  KDE, wlroots protocols and X11 on Linux; hooks and `SendInput` on Windows.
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

## Diagnostics and experiments

```sh
mkc probe            # add --json for machine-readable output
```

On Linux the probe reports the session, the portal versions and capabilities, the compositor's
Wayland protocols, X11, and which of them mkc uses here. On Windows it reports the build, the
session, integrity level and input desktop, and each monitor's DPI.

`mkc spike` exercises each desktop's interfaces by hand; `mkc spike --help` lists the
experiments.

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

A release's files, written to `target/release-assets/`: the executables, `.deb` and `.rpm`
packages, the third-party license notices and `SHA256SUMS`, with winget's manifests in
`target/winget/`. It takes `dpkg-deb` and `rpmbuild`; `--without rpm` leaves a part out.

```sh
cargo xtask package
```

Pushing a tag such as `v1.0.0`, matching the version in `Cargo.toml`, runs CI in full and drafts
a GitHub release with those files.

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

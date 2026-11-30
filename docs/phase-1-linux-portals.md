# Phase 1: the Linux portal path on GNOME 50

Tested on 2026-11-30 on Ubuntu 26.04.1 with GNOME Shell 50.1, mutter `50.1-0ubuntu2.5`,
xdg-desktop-portal 1.21.1 and xdg-desktop-portal-gnome 50.0, using two monitors (1366×768 at
(0, 312) and a primary 2560×1080 at (1366, 0)) and a Logitech G502 mouse. The portals reported
RemoteDesktop 2, InputCapture 1, Clipboard 1, Registry 1 and GlobalShortcuts 1.

## Results

| Goal | Result |
|---|---|
| Keys and motion injected with no prompt after the first grant | **Met.** The first start showed the consent dialog; later starts took 0.0 s with the stored restore token. The pointer square and the Mute key's volume overlay appeared on both runs. |
| Clipboard portal on the RemoteDesktop session | **Works.** Text offered by one session was read back exactly by a second session. |
| An edge crossing captured and released cleanly | **Met** on all four edges with a physical mouse, with the right-edge caveat below. |
| InputCapture version 2, with restore tokens | **Not tested.** xdg-desktop-portal-gnome 50.0 implements only version 1, which asks for consent every session. This needs GNOME 51 or Plasma 6.8. |

## Findings

### The Registry portal needs a desktop entry

Registering the app ID fails with `App info not found for 'io.github.siteauditor.mkc'` until
`~/.local/share/applications/io.github.siteauditor.mkc.desktop` exists. `mkc spike desktop-entry`
writes it, and `install --user` must write it too. Registration must also come before every other
portal call on the D-Bus connection.

### GNOME Shell's top-bar barrier hides part of the right edge

GNOME Shell puts its own pointer barrier on the right edge of the primary monitor, covering the top
bar's height (`_updatePanelBarrier` in `js/ui/layout.js`). It lies on the same line that
InputCapture's right-edge barrier must use, and mutter registers a hit on only one barrier at a
time. Five right-edge pushes failed to start a capture. A push at mid-height then succeeded, as did
pushes on the other three edges and injected motion at mid-height. The failed pushes most likely
landed in the top-bar band, though their exact position was not recorded.

So when the peer sits to the right of the primary monitor, the top-bar band does not switch. mkc
should say so, and offer a switching hotkey.

### Capture

- mutter creates its capture devices ("captured relative pointer", "captured keyboard") only once
  the libei receiver binds pointer, button and scroll, or keyboard, so the receiver must be
  serviced from the start.
- libei's `start_emulating` arrives before the portal's `Activated` signal, which makes it the
  earliest sign that capture began.
- While a capture is active, mutter also captures injected (EIS) input. The agent must never inject
  locally while capturing locally, or its own input loops back to it.
- mutter accepts a barrier only on a monitor's edge line, not overlapping any monitor and not
  between two monitors. Right and bottom barriers therefore lie one past the last pixel.
  `edge_segments` in `crates/platform-linux/src/portal/barriers.rs` computes the outer edges.

### Library and portal details

- ashpd 0.14.3's `remote_desktop` feature does not build without `screencast`.
- ashpd drops any signal it cannot deserialize, without an error. When a signal seems not to
  arrive, check the bus with `dbus-monitor`.
- The Clipboard portal's pipes arrive non-blocking.
- With no parent window, the portal logs "Failed to associate portal window with parent window",
  which is harmless.

## Reproducing

```sh
mkc spike desktop-entry
mkc spike inject
mkc spike clipboard write "some text" & sleep 3; mkc spike clipboard read
mkc spike capture --edge right               # push into the edge yourself
mkc spike capture --self-test                # injected motion does the pushing
mkc spike capture --with-remote-desktop      # a person pushes; injected motion after 30 s
dbus-monitor --session "interface='org.gnome.Mutter.InputCapture.Session'"   # watch Activated
```

## Open items

- InputCapture version 2 and its restore tokens, on GNOME 51 or Plasma 6.8.
- An upstream mutter report: an InputCapture barrier that shares a line with a shell barrier never
  activates.
- A switching hotkey through the GlobalShortcuts portal, for edges and bands that cannot switch.

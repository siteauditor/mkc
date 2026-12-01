# Phase 4, milestone 7: more Linux desktops

Until this milestone, mkc on Linux needed the desktop portals for input capture and remote
desktop, which only GNOME and KDE offer. Two more backends now cover the rest:
- **X11 sessions**: Xfce, MATE, Cinnamon, i3 and older desktops;
- **wlroots compositors**: Sway, Hyprland, niri, labwc, river and Wayfire.

Each shares input and the clipboard both ways, as the portal backend does.

mkc picks the backend at start:
- an X11 session, by `$XDG_SESSION_TYPE` or a `$DISPLAY` without `$WAYLAND_DISPLAY`, gets X11;
- a Wayland compositor that offers the wlroots protocols gets those;
- any other Wayland desktop gets the portals.

`mkc probe` says which it would pick, in a new **Backend** section, beside a new **X11** section.

The newer capture portal ("InputCapture version 2") was already handled. mkc uses it with a
restore token wherever the portal offers it, so the consent dialog shows once, not at every
start. That is GNOME 51 and KDE Plasma 6.7–6.8. On GNOME 50 the portal offers only version 1,
so that path is untested here.

## X11

Everything goes through `x11rb`'s own connection, written in Rust, so the binary links and
loads no X library. Under XWayland mkc refuses X11: it is a guest of a Wayland desktop, whose
own way mkc takes.

- **Injection**: XTest. The pointer is placed by absolute position on the monitors RandR
  reports, so the controlling machine's already-accelerated motion is not accelerated again.
  Lock keys follow the controlling machine's, read from the keyboard's lights.
- **Edges**: XInput 2 raw motion, which arrives over any window. Motion that pushes outward while
  the pointer sits on an outer edge is a crossing, reported once per push. This works on every
  X server, with or without pointer barriers.
- **Capture**: mkc grabs the pointer and the keyboard, as Synergy has long done.
  - The pointer is hidden by an invisible cursor and parked mid-monitor. Each motion is its
    distance from there, after which the pointer goes back.
  - XKB's detectable key repeat stops a held key from arriving as release and press pairs.
- **This machine's own input** shows as raw events from devices other than XTest's own, so
  touching the mouse takes control back.
- **Clipboard**: the CLIPBOARD selection, offered and read lazily as on the other desktops.
  - XFixes reports each change, and mkc asks the new owner for its TARGETS.
  - Reads for a peer and answers to other programs' requests both handle INCR, the piecewise
    transfer of large copies.
  - Text comes as UTF8_STRING, `text/plain;charset=utf-8`, `text/plain` or Latin-1 STRING.
  - A password manager's copy, marked `x-kde-passwordManagerHint`, stays here.

## wlroots

These compositors offer no input portals, but Wayland protocols of their own, as lan-mouse uses
them.

- **Injection**:
  - a virtual pointer, placed by absolute position;
  - a virtual keyboard, which reuses the keymap the compositor gave mkc's own keyboard.

  wlroots takes a virtual keyboard's modifier state from the client, so mkc sends it, knowing
  each modifier key from the keymap's `modifier_map` lines. A seat without a keyboard gets the
  standard PC keymap with a US layout. On such a seat, as on a headless one, mkc creates its
  virtual devices first, since a pointer or keyboard asked for before the seat has one stays
  inert.
- **Edges**: one-pixel layer surfaces on the overlay layer, along each stretch of a watched
  edge. The pointer touching one is a crossing. They exist only while edges are watched, so they
  never sit in the way while another machine controls this one.
- **Capture**:
  - the pointer is locked to that strip and hidden, and its relative motion read;
  - the strip takes the keyboard exclusively;
  - the compositor's shortcuts are inhibited, so Super and the like reach the other machine.

  A returning pointer lands three pixels in from the edge, off the strip, so it does not cross
  straight back.
- **This machine's own input** cannot be told from mkc's here, so taking control back takes the
  release keys on the controlling machine; mkc says so at start.
- **Clipboard**: wlr-data-control, lazy both ways.
  - Pipes are read and written on threads of their own.
  - mkc marks its own offers with a private type unique to the connection.
  - It skips the compositor's first selection event, which describes the clipboard as it was
    rather than a change.
  - The newer ext-data-control can follow, once older Sways such as Ubuntu 24.04's are gone.

## Starting at sign-in

Desktops that never start systemd's graphical session, as Xfce and MATE may not, would never
start mkc's user service, and systemd would not know their display.

`mkc install --user` therefore also writes an XDG autostart entry, `~/.config/autostart/mkc.desktop`,
which every desktop runs at sign-in. It runs `mkc start --session`, which:
- hands systemd the session's `DISPLAY`, `XAUTHORITY`, `WAYLAND_DISPLAY`, `XDG_SESSION_TYPE`,
  `XDG_CURRENT_DESKTOP` and `DBUS_SESSION_BUS_ADDRESS`;
- starts the unit.

Where systemd started mkc already, as on GNOME, it does nothing. `mkc uninstall --user` removes
the entry.

## Tests

The backends are tested against real display servers, started for each test:
- **X11** against Xvfb;
- **wlroots** against a headless Sway, with a second connection playing the user's mouse,
  keyboard and other programs.

CI installs both on its Linux runners. Without them, the tests pass without running and say
so.

- **X11**:
  - another machine places the pointer, and it leaves by the left edge where expected;
  - a push past a watched edge is a crossing;
  - captured, the pointer parks, and motion and keys become events;
  - released, the pointer returns beside where it left and the grab is gone;
  - the clipboard works both ways, including a 1 MB copy in INCR pieces.
- **wlroots**:
  - another machine places the pointer and it leaves by the left edge; an observer's strip
    confirms where the real cursor went;
  - a push into a watched edge is a crossing;
  - captured, the pointer locks, and motion and keys become events;
  - released, the edge works again;
  - the clipboard works both ways, including 1 MB.
- **Pure functions**:
  - the keymap's modifier map;
  - X button numbering around the wheel;
  - raw XInput axes;
  - wlroots clipboard types;
  - the choice of backend;
  - the autostart entry.

Here, Xvfb and Sway ran unpacked from Ubuntu's packages into a scratch folder, so nothing was
installed. All eight backend tests passed five runs in a row.

## Not done

- **Live use**: neither backend has run on a real Xfce or Sway desktop with a person at it
  yet, only against these servers.
- **ext-data-control**: for the wlroots clipboard, once its older form is no longer needed.
- ~~**Local input on wlroots**~~: since [the review fixes](phase-4-review-fixes.md), the
  compositor's idleness reports (ext-idle-notify) reveal this machine's own input, as GNOME's idle
  monitor does there.

# Phase 4, milestone 3: the settings window

mkc now has a settings window, opened with `mkc settings` or the tray menu's **Settings…**. It
shows this machine's screens to scale and each paired machine beside the edge that leads to it.
To move a machine, drag it to another side. The window also pairs machines and forgets them. It
runs in a process of its own and talks to the running agent over the same local channel as the
CLI, so the agent itself has no GUI toolkit.

Changes now apply while mkc runs, so moving a machine, pairing or `mkc peer add` takes effect at
once. On GNOME 50 the capture dialog no longer comes back for them.

## The window

- **Screens**: this machine's monitors drawn to scale, labelled with their sizes, and each paired
  machine as a tile beyond its edge, green while connected. A tile is sized like that machine's
  own desktop at the same scale, once it has connected and sent its monitors. Dropping a tile
  near another edge moves the machine there. A machine already beyond that edge swaps places
  with it.
- **Machines**: the paired machines, with their OS, connection and round trip, an edge to choose
  from a list (the keyboard's way to move them), and **Forget**. Below them, other machines
  running mkc on the network.
- **Pair**: show a code here, or type the code another machine shows. The machines showing a
  code appear by themselves, from discovery.
- **About**: mkc's version and key, and Slint's About panel, which Slint's royalty-free license
  asks for.

Without a running agent, the window says so and offers **Start mkc**.

## How it works

- **Toolkit**: Slint 1.19, with winit and the software renderer, so it needs no GPU. Its
  accessibility support reaches screen readers through UI Automation on Windows and AT-SPI on
  Linux.
  - mkc uses Slint under the Slint Royalty-free License, chosen over GPLv3. mkc's own code
    stays MIT OR Apache-2.0.
  - `deny.toml` allows that license, and the About tab shows Slint's panel.
- **Still one file per OS and CPU**: on Linux, winit loads libwayland, libxkbcommon and the X11
  libraries at run time, and Slint loads libfontconfig the same way (`fontconfig-dlopen`). The
  Linux binary still links only libc, libm, libpthread and libdl. On Windows the window adds only
  system DLLs: DirectWrite, the theme and DWM libraries, COM, and UI Automation
  (`uiautomationcore.dll`), now on the import check's list. The window roughly doubled the
  release binaries: 27 MB for Linux x86_64 and 19 MB for Windows x64, from about 10 MB.
- **The window's process**: a worker thread asks the agent for its state once a second, and
  touches the window only when something changed, so lists keep their selection. Each action is
  one request over the local channel:
  - `PeerSetEdge` moves a machine, and `PeerRemove` forgets one;
  - the pairing requests from milestone 2 show or type codes;
  - the pairing state now carries the code shown, so the window shows a code opened from the CLI
    too.
- **Live settings in the agent**: a change to the settings file applies to the running session
  if only the peers changed.
  - Trust and dialing update in place, and a forgotten machine's link closes.
  - The engine takes the new peers. A crossing with a forgotten machine ends as a lost
    connection would.
  - The desktop gets the new set of edges. On Linux the capture session replaces its barriers
    (the portal's `SetPointerBarriers`, called again on the running session), which needs no new
    consent. Barrier IDs never repeat within a session, so a late activation of an old barrier
    cannot pass for a new one.
  - A change of name, port or release keys still starts the session over. So does the first
    peer on a Linux machine that had none, since capture needs the user's consent once.

## Tests

- The layout, in `crates/ui/src/layout.rs`:
  - the desktop keeps its proportions in the middle of the canvas;
  - each tile sits beyond its edge and stays on the canvas;
  - a dropped tile takes the nearest edge, with the desktop's corners splitting the regions.
- The engine:
  - a machine moved to another edge gets barriers and watching there, and stays connected;
  - a machine forgotten mid-crossing hands the pointer back.
- The settings: moving a machine onto a taken edge swaps the two.

## Starting at login

The first reboot with mkc installed as a service showed two problems, now fixed:

- **The tray icon**: mkc can start before the desktop's tray, which GNOME loads as an extension a
  moment after the shell. mkc then waits for the tray and shows the icon once it is there,
  instead of going without one.
- **The session ending**: GNOME ended mkc's input session a few seconds after the user allowed
  it, while the login was still settling. mkc took that as a normal exit, so systemd did not
  start it again. A desktop that ends mkc's session is now an error: mkc tries again after 10
  seconds, which on GNOME asks for consent once more. A session that ran over five minutes before
  failing starts the waits between tries over.

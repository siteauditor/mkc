# Phase 4: the review fixes

After milestone 7 the whole of mkc was reviewed: its command line and documents, its settings
window and tray, its core behaviour, and its installation, service and security. The review
found about 110 problems and missing features, grouped A to G. This round fixes or adds all of
them, with the few exceptions under [Not done](#not-done).

## A. Security of the Windows service

- **The service's folder is mkc's alone.** Users may create folders in `%ProgramData%` before
  any service exists, so the service never adopts a folder someone else made.
  - At install, and at every start of the service and its agent, mkc checks that the folder and
    everything in it belong to the system account, administrators, TrustedInstaller or the
    installing administrator, and that none of it is a link.
  - A folder that fails is moved aside as `mkc.untrusted-<time>`, and a fresh one made.
  - A folder that passes has its owner set to administrators and its access list set again on
    everything in it: full access for the system account and administrators. An `OWNER RIGHTS`
    entry leaves an item's owner nothing beyond reading its access list.
  - `mkc agent --system` refuses to run as anything but the system account.
- **The service's pipe cannot be impersonated.**
  - The signed-in user may read and write the service's pipe (`0x12019b`), but no longer make
    instances of it, which would let a program answer in mkc's place.
  - Clients open pipes without that right, and check the pipe's owner: the system account or
    administrators for the service's, the user or administrators for the user's own. A pipe
    someone else made is reported, not trusted.
  - The serving loop no longer stops if one instance cannot be made; it retries.
- **The elevated installer takes nothing from the user.**
  - Program Files, ProgramData and System32 come from Windows' known folders, not from
    environment variables, which a user can set for their own elevated processes.
  - `netsh` runs by its full path.
  - The executable is linked with `/DEPENDENTLOADFLAG:0x800`, so the DLLs it imports load from
    System32 only, never from the folder it sits in. `cargo xtask check-imports` refuses a
    Windows build without it.
- **The service keeps only the privileges it needs:** SeTcb, SeAssignPrimaryToken,
  SeIncreaseQuota and SeChangeNotify. The service's registration drops the system account's
  others, such as debugging any process or reading any file, and so does the agent it starts.
- **Floods cannot fill the disk.**
  - Refused connection attempts are logged once per address, then summed up every ten minutes,
    for at most 256 addresses.
  - The log is set aside once it passes 8 MiB while mkc runs.
  - QUIC accepts at most 64 handshakes at a time.
- **Requests that add trust or share more take an administrator** on the service's pipe:
  - pairing, cancelling a code, and adding a peer by key;
  - stopping mkc;
  - turning clipboard sharing on, or changing its size.

  Forgetting or moving a machine and sharing less stay open to the signed-in user. The installer
  lists the peers it carries over from the user's settings.
- **Public networks hear nothing from mkc.**
  - On Windows, mkc asks the system how it rates each network, every half minute, and neither
    announces nor listens by multicast DNS on public ones.
  - `discovery = false` in the settings turns discovery off everywhere.
- **Installed copies are only their owner's to change** (mode 0755 on Linux, whatever the
  download's mode), and lose the download's mark of the web on Windows.

## B. Input that got stuck or went wrong

- **Monitors that come, go or change are followed**:
  - X11: RandR's notifications, and a look every second for monitor definitions without one.
  - wlroots: outputs added and removed in the registry, and xdg-output's changes; the edge
    strips are made anew.
  - GNOME and KDE: InputCapture's `ZonesChanged` sets the barriers again, and the injection's
    regions are followed.
  - Windows: a look every second.

  Each backend reports `Event::Monitors`; the engine tells peers that understand the new
  `layout` capability, and their tiles follow.
- **Two machines crossing into each other at once no longer freeze.** The machine with the larger
  key keeps its crossing, and the other gives way and takes its pointer. A machine busy with
  another crossing answers `Enter` with `Return`, so the other machine takes its pointer back at
  once. Crossings and clipboard offers are numbered from a random start each run.
- **No stuck keys on Windows**:
  - In user mode, mkc ends a capture when Ctrl+Alt+Del, Win+L or an admin prompt takes the
    keyboard, or when Windows dropped the hooks for a while, so the other machine releases what
    it holds.
  - Modifiers held as the pointer leaves are passed on at their first repeat, and their release
    reaches Windows too.
  - Caps Lock, Num Lock and Scroll Lock toggle on both machines, so the next crossing does not
    undo them.
- **X11**:
  - A drag, or a menu holding the pointer, does not cross an edge.
  - The X server's key repeats are not passed on: the other machine repeats a held key itself.
- **Lock keys match on GNOME and KDE** from the compositor's own modifier state, both when
  crossing and when another machine's pointer arrives.
- **On wlroots compositors and KDE**, touching this machine's own mouse takes control back. It
  works through the compositor's idleness reports (ext-idle-notify), as GNOME's idle monitor does
  there.

## C. Health shown honestly

- **Problems show:**
  - `mkc status`, the settings window and the tray say what does not work: a refused capture, a
    missing clipboard, and the like.
  - While mkc waits to try again after an error, they say why and when; `mkc reload` and the
    window's **Try again** try at once.
  - Each paired machine says why it cannot connect, as when it forgot this one.
- **A refused permission is respected.** Cancelling GNOME's question whether mkc may control
  this machine no longer brings the question back every few minutes: mkc waits until asked.
- **The tray has a picture for each state**, told apart by shape as well as colour: alone,
  connected, away, starting, and a problem. Each is drawn smoothly at whatever size the tray
  wants.
- **The command line**:
  - `mkc stop` and `mkc reload` say when they were refused, and why; `reload` checks the file
    first and keeps the settings in use if it has a mistake.
  - Errors read as one line, with no programmer's dumps.
  - `mkc status` exits with 3 when mkc is not running, and 1 while it does not work, and gives one
    instruction rather than three.
  - `mkc log` shows where the log is, and its latest lines.

## D. The settings window and the tray

The window was laid out anew, and its state and its changes no longer get in each other's way.

- **The top of the window**:
  - A status line shows a coloured dot, and the state in words.
  - When something does not work, a banner says what, with **Try again** and **Open log**.
  - When mkc is not running, one panel says so, with **Start mkc**, rather than showing tabs of
    wrong defaults.
- **Notes**: each tab says how its last action went, where it was done, marked ✓ or ⚠. Notes
  that something worked clear after a few seconds.
- **Screens**:
  - The canvas fills the window.
  - The largest monitor is marked "This computer".
  - While a tile is dragged, a bar shows the edge it will land on; dropping on a taken edge swaps
    the two machines, and says so.
  - A tile keeps its place until mkc moves it, and goes back if the drag is cancelled. A click is
    not a drag.
  - Tiles also move with the arrow keys.
  - The keys that bring the pointer back are named.
- **Machines**:
  - **Forget…** asks first, and reminds to forget this machine on the other one too.
  - Each machine's side, alignment and problem show, with **Switch to it** when connected.
- **Pair**:
  - It scrolls.
  - The machine to pair with is kept by its key as the list changes.
  - A machine that does not show up can be given by its address.
  - **Pair** waits for six digits, and for the pairing to end, while the window keeps
    refreshing.
  - The side defaults to a free one, and the taken ones say who is there.
  - The code is cleared once spent.
  - Under the service, **Pair as administrator…** opens an elevated window.
- **Clipboard**: the size is a choice of sizes, saved once, not at each keystroke.
- **This machine** (new): rename it, choose the keys that bring the pointer back, keep corners
  from crossing, need a push before crossing, lock screens together, and turn discovery off.
- **About**:
  - It shows the running mkc's version.
  - The key can be selected and copied.
  - Slint's badge is smaller.
- **Accessibility**:
  - Every control has an accessible name, such as "Side of laptop" or "Forget laptop".
  - The tiles are buttons that work from the keyboard.
  - Colours pass WCAG AA with white text.
- **One window**: a second request, from the tray or `mkc settings`, brings the open window
  forward. The window has Wayland's app ID, so GNOME shows mkc's icon for it.
- **The tray**:
  - A click opens the settings window; the menu is on the other button.
  - The menu can keep the pointer on this screen, and says that Quit lasts until the next
    sign-in.
  - Machine names with `&` show right on Windows.
- **Reachable after Quit**:
  - mkc has an entry, with its icon, in the Linux app menu and the Windows Start menu.
  - The Windows executable carries mkc's icon.
  - Double-clicking `mkc.exe` opens the settings window.

## E. Both machines in agreement

- **Moving a machine moves this one on it too.** Each side tells the other where its user placed
  it, with the time; the newer placement wins, on connecting and on every move.
- **Copies survive sleep and restarts.**
  - A machine that connects is offered the latest copy, with its age, and the newer of two copies
    wins.
  - Copied text up to 256 KB is fetched at once, so pasting it is instant and still works after
    its machine went away.
  - Large pastes wait up to 30 s.
- **Peers are found again without discovery** at the address they were last reached at.
- **A machine that restarted is taken back at once**, rather than once its old link times out:
  each run marks its links, and a new run's link replaces an old one's.
- **Renaming and new release keys apply live**, without starting over, which on GNOME 50 would
  ask for capture again.

## F. First run, installing and the documents

- **The README** now starts with what to download, how to install, what to allow and how to
  pair. It has a troubleshooting section, a settings file reference and known limits.
- **The command line**:
  - `mkc --help` explains mkc in a sentence, lists commands in the order they are needed, hides
    the internal ones, and ends with a quick start.
  - `install` and `uninstall` need no `--user`.
  - New commands: `rename`, `reload`, `log`, `lock`, `switch`, `switching`, `peer move` and
    `peer align`.
  - `peer` commands go through the running mkc, so they work for anyone signed in when mkc runs
    as the Windows service.
  - Names match whatever their case, and a wrong name lists the right ones.
  - `install` says what comes next: what to allow, `mkc pair`, and on Linux whether
    `~/.local/bin` is on PATH yet.
  - `uninstall` says where the settings and key stay, deletes the running copy once it has
    ended, and reminds to forget this machine on the others.
- **Settings errors** name the file and the line, in plain words. A peer's address may be a host
  alone.
- **`mkc probe`** no longer mentions a uinput mode mkc does not have. On GNOME it marks the
  wlroots protocols as not needed rather than missing.
- **Linux without systemd's user manager**: the autostart entry runs mkc itself. On Sway,
  Hyprland, i3, niri and river, `install` gives the line to add to the compositor's
  configuration.
- **`install --system` is safe to fail**:
  - The user's own mkc stops only once the service is set up, and a failed upgrade starts the old
    service again.
  - A firewall that refuses the rule is a note, not a failure.
  - The peers of both the user's and the service's settings are kept.
  - Installing as an administrator who is not the signed-in user says so.
  - The service asks the user's own mkc to stop, rather than contending for the port.
- **Two users on one machine**: when another user's session takes the screen, mkc steps aside,
  freeing the port, and comes back with its user. A locked screen does not count.

## G. New features

- **Corners kept from crossing** (`[switching] corner`): a window's close button and the
  desktop's hot corner stay reachable.
- **A push needed before crossing** (`delay_ms`): the first touch of an edge waits, and a push
  that lasts crosses. On wlroots, a push against a strip is reported again as it goes on.
- **Keep the pointer on this screen**: from the tray, the window, or `mkc lock`.
- **Switch to a machine at once**: from the window or `mkc switch`, on Windows, X11 and wlroots.
  GNOME and KDE hand over the pointer only at an edge, which mkc says.
- **Screens of different sizes line up** as chosen for each machine (`align`): end to end, at
  the top or left, in the middle, or at the bottom or right.
- **Pointer speed across scales**: on Windows each monitor's scale is reported, and motion goes
  out and comes in as 96-DPI pixels, so it moves as far by eye on screens of different scales.
- **Clipboard**: text is fetched ahead, and large pastes wait longer (see E).
- **Screens lock together**, if wanted (`lock_together`): a machine whose screen locks tells the
  others, through the new `lock` capability.
- **Machines that are not side by side**: pair the far one directly on a free side, and switch
  to it.

## Protocol

New messages go at the end of `Message`, behind capabilities, so older peers are unaffected:
- `Monitors` and `Placement`, behind `layout`;
- `ClipboardOfferAged`, behind `clipboard` version 1;
- `ScreenLocked`, behind `lock`.

A `session:<number>` capability marks each run of mkc.

## Tests

New tests:
- **Engine**:
  - crossings started at once, both ways;
  - a turned-back crossing;
  - placements, and the newer one winning;
  - the latest copy on connecting, and the newer copy winning;
  - text fetched ahead and pasted after its machine left;
  - kept corners, the switching delay, keeping and switching, and aligned screens;
  - screen locks.
- **Real compositors**:
  - Sway gaining a monitor, and the edge moving to it;
  - Sway noticing this machine's own input;
  - Xvfb's monitors changing, and placement following.
- **Network**:
  - a refused key reported as such;
  - a restarted peer taken back at once. That test fails without the fix: the old link held on
    for ten seconds.
- **The pieces**:
  - refusal notices summed up;
  - a cancelled dialog told from other errors;
  - settings mistakes;
  - the autostart entries;
  - the tray's five pictures each distinct without colour;
  - pairing codes;
  - key combinations in words.
- **The release check** requires System32-only DLL loading.

**Tried live on Xvfb**, two test agents on one machine:
- the settings window in every state: running, stopped with a banner, not running, and at 150 %;
- dragging, with its edge bar, a swap, and its note;
- Forget's question;
- pairing in the window, by address;
- a machine moved on one agent following on the other;
- every new command.

## Not done

- **The Windows parts were built and linted, not run here**:
  - the folder and pipe checks;
  - the service's privileges;
  - the DPI scaling;
  - stuck-key handling at the lock screen;
  - the Start menu shortcut and icon;
  - the tray's new menu.

  Their tests run in CI, and the rest needs the real PC.
- **Files** are not shared.
- **Global hotkeys** for switching and keeping the pointer: the tray, the window and the command
  line do these instead, since no portal lets GNOME or KDE apps watch the keyboard.
- **Forwarding through a middle machine**: pairing the far machine directly covers it, within
  four per machine.
- **Signed Windows builds**: milestone 8.

# Phase 4: hotkeys, relaying, and copied files

Three features left open after the review fixes. The review had said GNOME and KDE give apps no
way to watch the keyboard; the GlobalShortcuts portal does exactly that, so hotkeys are here too.

## Hotkeys

- **What they do**:
  - `lock` toggles keeping the pointer on this screen;
  - `next` sends the pointer to the next connected machine, by edge (left, right, top, bottom),
    and from the last one back here;
  - a peer's own `hotkey` sends the pointer straight to that peer.
- **Settings**: `[hotkeys] lock` and `next`, and `hotkey` on a `[[peer]]`, each a list of W3C key
  codes held together. They must differ from each other. `mkc hotkey TARGET KEYS…` and presets
  in the settings window's **This machine** tab set them.
- **Where they are seen**:
  - **While the pointer is on another machine**: the engine sees the captured keys itself. When a
    hotkey's chord completes, the completing key, and later its release, go nowhere, so the peer
    never sees the chord.
  - **Here, on Windows**: the low-level hook watches for the chords in every mode.
  - **Here, on X11**: `XGrabKey` on the root window, once for each combination of Caps Lock and
    Num Lock, so the locks do not hide a hotkey.
  - **Here, on GNOME and KDE**: the GlobalShortcuts portal, with ids `hotkey-0`, `hotkey-1`, …,
    and the keys as preferred triggers, such as `CTRL+SHIFT+F12`. The desktop asks once and may
    let the user change the keys.
  - **Here, on wlroots**: nothing; a limitation says to bind keys to `mkc lock` and
    `mkc switch NAME` in the compositor's configuration.
- **Moving the pointer straight between peers**: while sending, a hotkey for another peer sends
  `Leave` to the old one and `Enter`, in a new crossing, to the new one, and capture goes on. If
  the new one refuses, the pointer comes back here.
- **GNOME and KDE** hand over input only at an edge, so a hotkey cannot send the pointer away from
  here there. Once it is away, the hotkeys move it on and bring it back.

## Relaying through a middle machine

A machine controlled by a peer passes the pointer on when it leaves by an edge other than the
one it came in by, if a connected peer sits there. Nothing changes in the protocol: the middle
machine is a receiver to the controller and a sender to the far machine.

- **Its own crossing**: the middle machine numbers its crossing to the far machine itself, and
  rewrites the epoch of every input message it forwards (`Key`, `Button`, `Motion`, `Scroll`).
  Motion goes as datagrams when the far machine takes them.
- **It injects nothing meanwhile**: it releases what it held and hides its pointer, as for any
  `Leave`.
- **Back**: the far machine's `Return` puts the pointer on the middle machine again, at the edge
  it left by, still the controller's. The middle machine sends the far one `Leave`, so it
  releases what it holds.
- **Ends**: the controller's `Leave`, its silence, the far machine's silence or disconnect, this
  machine's own input, and shutdown each end both crossings properly.
- **Heartbeats** go both ways, in each crossing's own epoch.
- **Tests**: `engine/tests.rs` relays in one engine. `tests/relay.rs` runs three engines over real
  QUIC: the pointer goes from desk through middle to laptop, a key typed on desk is pressed on
  laptop and not on middle, and it comes back.

The clipboard is not relayed: copies travel between machines paired with each other.

## Copied files

- **On the wire**: a new clipboard format, `application/x-mkc-files`, which older peers ignore.
  Its data is a postcard `Bundle` of entries, each a path relative to what was copied (`/`
  between parts) and a folder or a file's bytes. It travels like any copy: offered at once,
  fetched only when pasted, chunked, and bounded by the clipboard's largest copy.
- **Checked before anything is written**: paths must be relative; parts may not be empty, `.` or
  `..`, hold `\ : * ? " < > |` or control characters, end in a space or a dot, or be a name
  Windows keeps for a device (`CON`, `NUL`, `COM1`, …). No path may appear twice, ignoring case,
  and a bundle holds at most 10,000 entries.
- **The desktops know copied files only as their paths**, one a line:
  - Windows: `CF_HDROP`, read from either its wide or its ANSI form, and written wide.
  - X11, wlroots and the portal: `text/uri-list` and GNOME's `x-special/gnome-copied-files`,
    with `file://` URIs percent-encoded. Only local files are read: other hosts and schemes
    are skipped.
- **`agent::files` sits between the engine and the desktop**:
  - It packs a read of copied files into a bundle, and unpacks a pasted bundle into a new
    folder under the staging folder, handing the desktop the paths of what was copied.
  - Both run on blocking threads, so input is never held up.
  - Links are left out when packing. Staging folders older than a day are removed.
- **Pasted once, not over and over**: GNOME's Files asked for a copy about ten times in six
  seconds, apparently each time it checked whether it could paste. So:
  - the engine keeps the latest copy it fetched for a paste;
  - pastes that come while one fetch is under way wait for it;
  - the files layer gives the same folder again for the same bundle;
  - Windows reads the clipboard one request at a time.
- **The Windows service's agent runs as the system account.** It packs and unpacks while
  impersonating the user signed in to its session (`as_session_user`), in that user's
  `AppData\Local\mkc\files`. As the system account, a list of copied files any app can write
  would let a user read files they cannot, and a link planted in the staging folder would let them
  write or delete anywhere.
- **Tests**:
  - bundle checks and round trips;
  - `CF_HDROP` and URI lists both ways;
  - packing and unpacking, and the layer between engine and desktop;
  - the X11 backend against Xvfb, both ways;
  - `tests/files.rs`, which copies a file and a folder of three megabytes on one engine and pastes
    them on another over real QUIC. Without the format in the shared list, it fails.
- **Fuzzing**: the `bundle` and `files` targets.

## Found live: Windows hides copied files from the service

On the user's PC, copying files from Linux to Windows worked. Copies made in Explorer never
reached Linux. `mkc spike clipboard watch`, run as the user, read the same copy as files. The
service's agent saw only an empty text.

- **The cause** is User Interface Privilege Isolation:
  - Windows filters clipboard formats between processes at different integrity levels.
  - Plain text and bitmaps pass. File lists (`CF_HDROP`), HTML, PNG and every other registered
    format do not.
  - The service's agent runs as the system account; the user's apps run at medium integrity.
  - Under the service, copied files, formatted text and PNG images were hidden in both directions:
    from Windows apps to mkc, and from mkc to Windows apps.
- **Ruled out**: Windows keeps a list of formats exempt from this filtering in the registry, but
  only standard formats can be named there, not registered ones like HTML. Changing it would also
  weaken a security policy for the whole machine.
- **The fix**: the service's agent leaves the clipboard to `mkc clipboard-helper`, which it
  starts as the user signed in to its session, at their apps' integrity level. Remote Desktop's
  rdpclip works the same way.
  - The helper runs mkc's ordinary clipboard code. It reports changes, renders pastes and reads
    copies for the agent.
  - **The pipes**: they talk over the helper's standard input and output, with
    length-prefixed postcard frames. The helper inherits those two pipe ends and no other handle
    (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`).
  - **Untrusted input**: the helper is the user's process, so the agent bounds its frames to the
    largest copy and keeps only formats mkc knows. It cuts long problem reports short.
  - **Restarts**: a helper that stops is started again after 1 s, then after twice as long each
    time, up to a minute. Before anyone signs in, there is no helper, and so no clipboard.
  - The helper ends when its input does, so it never outlives the agent.
  - mkc run as the user, without the service, keeps the clipboard in its own process as before.
- **Tests**: `the_clipboard_helper_carries_copied_files_both_ways` runs the helper's code over
  real pipes on CI's Windows desktop.
  - Another process copies a file through .NET's file drop list, as Explorer does; the helper
    reports it and reads its path.
  - The helper then offers a peer's files, and another process pastes them.
  - The switch to the user's account itself needs the service, so it is checked on a real PC.

## Also fixed

- `pairing_again_the_same_way_changes_nothing` failed on ARM64 CI. Pairing again restamped the
  placement time, so a second ticking over between the two pairings changed the settings. The
  same place again is now no new placement.
- **The Windows release smoke test** could not reach the service. Before the pipe existed,
  `open_pipe_client` returned the HRESULT, not the Win32 code. Callers that wait for the pipe look
  for "not found", so they gave up at once. It now returns the Win32 code; a test checks this.
- **X11 tests** each use their own display number, so they no longer collide when run in
  parallel.

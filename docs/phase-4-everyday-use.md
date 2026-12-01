# Phase 4, milestone 1: everyday use

mkc now runs in the background from sign-in, with a tray icon and a log, and the `mkc` command
talks to the running copy. Tested on 2026-12-01 on the two machines from phase 3: Ubuntu 26.04
with GNOME 50.1, and Windows 11 build 26300.

## Results

| Goal | Result |
|---|---|
| mkc starts at sign-in, in the background, with no terminal | **Met on Linux**: `mkc install --user` set up the systemd user service, which started at once and runs mkc with no terminal. On Windows the install started mkc in the background and set up the Run key; no console window was reported. The start at the next sign-in is still to be seen on both. |
| A tray icon shows the state and has Quit | **Met on both**, after a fix: the first Windows build ended mkc at every click on its icon (below). |
| `mkc status`, `stop`, `start` and `peer …` reach the running mkc | **Met on both.** |
| A log file | **Met**: UTC timestamps, set aside as `agent.log.1` past 1 MiB. A background mkc logs its panics too. |

## How it works

- **The agent** (`mkc agent`) is `mkc run` in the background: it logs to a file and shows the tray
  icon. `mkc peer add` and `mkc peer remove` make it start over with the new settings, which on
  GNOME 50 means the capture dialog again. *(Since milestone 3, settings changes apply live; see
  [the settings window](phase-4-settings-window.md).)*
- **The local channel** carries one JSON request and one JSON answer per connection. It also keeps
  a second agent from starting.
  - Linux: a Unix socket in `$XDG_RUNTIME_DIR/mkc`, answered only for processes of the same user,
    checked by the caller's credentials.
  - Windows: a named pipe whose name carries the user's SID, whose access list names that user
    alone, and which refuses remote clients.
- **`mkc install --user`** needs no administrator rights. `mkc start` starts the installed copy
  again after a Quit or `mkc stop`, the way sign-in would.
  - Linux: `~/.local/bin/mkc` and the systemd user service `mkc.service`, bound to
    `graphical-session.target`. It restarts after a failure, at most 3 times in 2 minutes, so a
    refused permission cannot become a loop of dialogs. *(Not so: mkc retried by itself without
    exiting, so the dialog came back every few minutes. Since [the review fixes](phase-4-review-fixes.md),
    a refusal waits for the user.)*
  - Windows: `%LOCALAPPDATA%\Programs\mkc\mkc.exe`, the user's Run key, and that folder on the
    user's `PATH`.
- **No console window on Windows.** mkc is a console program, so that shells wait for its
  commands. Its manifest asks Windows 11 24H2 (build 26100) and later for no console when it
  starts outside a terminal (`consoleAllocationPolicy`). On older Windows the background agent
  gives back the console it was given, which may flash briefly.
- **The tray icon** is drawn in code at each size, so mkc ships no image files.
  - Windows: `Shell_NotifyIconW` from a thread with a hidden window. The icon comes back when
    Explorer restarts, and the menu opens from the keyboard too (Win+B, then Enter).
  - Linux: a StatusNotifierItem, through ksni. KDE shows it; GNOME needs the AppIndicator
    extension, which Ubuntu enables. Without one, mkc works the same with no icon.
- **On Linux**, mkc writes its desktop entry if it is missing, which the portals need. If GNOME's
  capture permission is refused, mkc keeps running and only receives.

## Findings

### Every click on the Windows tray icon ended mkc

The window procedure kept the tray's state borrowed while it showed the menu. `TrackPopupMenu`
runs a message loop of its own, which calls the window procedure again before the first call
returns. That second call found the state borrowed and panicked. A panic cannot unwind out of a
function that Windows calls (`extern "system"`), so the process aborted. Now:
- the state is released before the menu opens, and a call that finds it in use goes without it;
- the window procedure catches any panic rather than ending mkc;
- the test `the_state_is_free_while_the_menu_is_open` opens the menu and checks the state from
  inside the menu's loop. GitHub's Windows runners have an interactive desktop, so in CI the test
  fails if no menu opens at all.

The same loop drops messages posted to the thread while the menu is open, so the icon now
refreshes when the menu closes.

### Embedding the manifest needed `mt.exe`

With `/MANIFEST:EMBED` and `/MANIFESTINPUT`, lld-link merges manifests. When it is built without
an XML library it hands the merge to Microsoft's `mt.exe`, which Linux does not have. CI's
lld-link was built that way, so both Windows release builds failed. The build script now writes
the compiled resource file itself (`RT_MANIFEST`, ID 1) and links it with `/MANIFEST:NO`: cross
builds need nothing beyond the linker.

### GNOME opened the tray menu only on a right click

GNOME's AppIndicator extension calls an item's `Activate` method on a left click, if the item has
one. mkc's item now has none (ksni's `MENU_ON_ACTIVATE`), so any click opens the menu, as on
Windows.

## Not done yet

- Seeing mkc start by itself at the next sign-in, on both machines.
- `mkc install --system`, so that mkc also works at the lock screen and over UAC prompts. That is
  milestone 5.

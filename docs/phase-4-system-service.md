# Phase 4, milestone 5: the lock screen and admin prompts

Windows keeps the lock screen, the sign-in screen and admin prompts (UAC) on a secure desktop,
Winlogon, which no program of the signed-in user can see or type into. Its own hooks don't see
input there, and `SendInput` doesn't reach it. Windows also keeps a user's programs from typing
into an elevated window, such as an admin terminal.

`mkc install --system`, run once as an administrator, installs mkc as a Windows service, which
runs mkc as the system account in the session at the console. That mkc follows input to the
secure desktop, so another machine's keyboard and mouse work there too: typing the password at
the lock screen or the sign-in screen, or clicking Yes in an admin prompt.

## Using it

In a terminal opened with **Run as administrator**:

```powershell
mkc install --system
```

- **What it sets up**:
  - it copies mkc to `%ProgramFiles%\mkc`, adds that folder to every user's `PATH`, and lets
    mkc through the firewall on private and domain networks;
  - it registers the service `mkc` and starts it.
- **This user's own mkc gives way**: its autostart and its copy go. The service takes over its
  settings and device key, so paired machines keep trusting this PC without pairing again.
- **Everyday commands are the same**: `mkc status`, the tray icon and the settings window work
  as before, and `mkc status` says mkc runs as the Windows service. The tray menu has no
  **Quit**, since the service would only start mkc again.
- **Changing whom this PC trusts now takes an administrator**:
  - `mkc pair` and showing a code work only in an elevated terminal. The settings window's Pair
    tab says so.
  - A pairing code shows only to an administrator.
  - Moving a machine to another edge, forgetting one and the clipboard settings stay open to the
    signed-in user.
- **Undoing it**: `mkc uninstall --system`, as an administrator, removes the service, the
  firewall rule and the `PATH` entry, and keeps the settings in `%ProgramData%\mkc`.
  `mkc install --user` then runs mkc for the user again.

## How it works

- **The service** (`mkc service`) runs as the system account in session 0.
  - **Starting mkc**: it keeps one `mkc agent --system` running in the session at the console.
    It gives the process its own token, moved to that session, and starts it on that session's
    default desktop (`CreateProcessAsUser`).
  - **Session changes**: it starts mkc again when a user signs in or out, or another session takes
    the console, so that mkc has the session's tray and its user's access.
  - **Stopping mkc**: it asks mkc to stop over mkc's pipe, so mkc releases what it holds and tells
    its peers, and ends it only if it lingers.
  - **Restarts**: a mkc that ends is started again after 2 s, and each quick failure doubles the
    wait, up to a minute. Windows starts the service itself again if it fails.
  - Its log is `%ProgramData%\mkc\service.log`.
- **Following the input desktop**: mkc started by the service looks every 250 ms at which desktop
  receives input.
  - When that changes, its input thread moves there (`SetThreadDesktop`) and starts its hooks
    again there, so hooks, `SendInput` and cursor placement all act on the lock screen or the
    prompt.
  - A capture in progress ends: the prompt is on this PC, and its user should see it.
  - As the system account, mkc also reaches elevated windows.
- **The sign-in screen**: the service starts mkc as soon as the console session exists, before
  anyone signs in, with this PC's settings. A peer's keyboard can type the password at boot.
  There is no tray there; once a user signs in, mkc starts again with one.
- **The clipboard goes through a helper**: mkc started by the service starts
  `mkc clipboard-helper` as the session's signed-in user, and talks to it over its standard
  input and output. The reasons and the details are in
  [hotkeys, relaying and copied files](phase-4-hotkeys-relay-files.md#found-live-windows-hides-copied-files-from-the-service).
- **Files**: `%ProgramData%\mkc` holds the settings, the device key and the logs.
  - Its access list, set by the installer and kept by mkc, lets in only the system account and
    administrators.
  - The device key is sealed with DPAPI for the machine. The installer, which runs as the user,
    opens the user's sealed key and seals it again for the machine.
- **The local channel**: mkc started by the service listens on `\\.\pipe\mkc-system-<session>`.
  - The pipe is open to the system account, administrators and the session's signed-in user.
  - The CLI and the settings window try it before the user's own pipe.
  - Each request carries whether its client was the system account or an elevated
    administrator. mkc impersonates the client for a moment and checks its token
    (`ImpersonateNamedPipeClient`, `CheckTokenMembership`).
- **Opening the settings window**: the tray's **Settings…** starts it as the signed-in user
  (`WTSQueryUserToken`), never as the system account. Explorer runs with less privilege than
  mkc, so the tray window lets its messages through (`ChangeWindowMessageFilterEx`). It also
  waits for a taskbar that is not there yet.
- **The user's own mkc**: on a PC with the service, it refuses to start, and `mkc install --user`
  refuses, so two mkc never compete for one port.

### Why pairing takes an administrator

mkc run by the service types into admin prompts for any machine it trusts. If any program of the
signed-in user could make it trust a machine, that program could click Yes in its own admin
prompt from that machine: a way around UAC. So with the service:
- whom mkc trusts lives in files only administrators can change;
- the requests that add trust, and showing a pairing code, take an elevated administrator.

The machines it already trusts are trusted as before, since the user chose them, and an
administrator chose to install the service.

### What it does not do

- **Ctrl+Alt+Del** (the secure attention sequence) can't be injected by any program. Windows 11
  doesn't ask for it at the lock screen unless a policy does.
- **Remote Desktop sessions** are not followed: the service follows the console.
- **Changes made under the service** stay with it: pairings made while the service ran are not
  copied back to the user's own files on `mkc uninstall --system`.

## Live test

Between Ubuntu 26.04 (GNOME 50) and Windows 11, on 2026-12-01:

- **Installing**: `mkc install --system` replaced the user's mkc, and Linux reconnected 4 s later
  with the same key, with no pairing again. Crossings worked at once through the service's mkc.
- **The lock screen**: with Windows locked (Win+L), the Linux keyboard typed the password and
  unlocked it.
- **An admin prompt**: the Linux mouse clicked Yes in the prompt that
  `Start-Process notepad -Verb RunAs` raised.
- **Not tried live**: the sign-in screen after a restart. It is the same desktop as the lock
  screen, and the service starts mkc there.
- **Since then**: switching desktops was 250 ms quicker, once stopping the old hooks stopped
  waiting out their watchdog's sleep. mkc also no longer starts its hooks again when it is on the
  input desktop already.

## Tests

- **Windows, on GitHub's runners**:
  - the input desktop opens and has a name;
  - a pipe with the service's access list tells an elevated client from others, as the test
    process's own elevation predicts;
  - the release build's smoke test installs the service with `mkc install --system`, finds mkc
    answering in the session with `mkc status`, prints both logs, and removes the service again.
- **The agent**:
  - a client that may not pair sees no pairing code;
  - session events are read by their codes.

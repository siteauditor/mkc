# Phase 4, milestone 8: releases

What a release publishes, and how. Signing Windows builds waits for a choice of certificate, and
winget and Flathub take public downloads, which a private repository has not; everything else is
here.

## What a release holds

- **The four executables**, as `cargo xtask dist` builds them. They are the downloads: each runs
  with nothing installed first, and `mkc install` installs it.
- **`.deb` and `.rpm` packages** for x86_64 and ARM64 Linux:
  - `/usr/bin/mkc`;
  - the desktop entry and icons, from the same code `mkc install` uses;
  - AppStream metadata, which software centres show;
  - the licenses, and the third-party notices.

  They depend on glibc 2.28 and nothing else. A prerelease version such as `0.1.0-dev` becomes
  `0.1.0~dev`, which sorts before `0.1.0`.
- **`THIRD-PARTY-LICENSES.txt`**: every crate built into any of the four executables, with the
  license files it ships.
  - It comes from `cargo metadata`, per target, following only the dependencies that run.
  - For a crate that ships no license file, it names the authors and the license, and the
    standard texts of MIT and Apache-2.0 follow at the end.
  - Slint's crates name the royalty-free license mkc uses them under.
- **`SHA256SUMS`**, as `sha256sum --check` reads it.

`cargo xtask package` makes all of it from `target/dist`, with `dpkg-deb` and `rpmbuild`, into
`target/release-assets`; winget's manifests go to `target/winget`.

## Windows

- **Version information**: the executable carries a `VERSIONINFO` resource, with the version,
  the publisher and the product name. A version with a suffix is marked as a prerelease. The
  build script writes the compiled resource itself, as it does the manifest and the icon, so no
  resource compiler is needed.
- **Installed apps**: `mkc install` lists mkc among Windows' installed apps, and
  `mkc uninstall` removes it from there.
  - The entry is under `Uninstall\mkc`, in `HKEY_CURRENT_USER` for this user, or in
    `HKEY_LOCAL_MACHINE` for the service.
  - It names the version, the publisher, the icon, the size and the command that removes mkc.
  - Started from there, outside a terminal, the service's removal asks for an administrator
    itself, and what was done stays on screen for five seconds.
- **winget**: the executable is its own installer.
  - The manifests offer it for each architecture in two scopes: `install --user` for this
    user, and `install --system` for the service, which needs elevation.
  - winget finds the installed copy by the `mkc` entry among the installed apps.
  - Submitting them takes a public release to download from.

## Linux

- A packaged mkc lives under `/usr`. `mkc install` leaves it there, rather than copying it to
  `~/.local/bin`, so the package manager's updates reach the mkc that runs.
- Switching to the package: `mkc install --user` from the packaged mkc removes a copy an earlier
  download left in `~/.local/bin`, which would come first on PATH. It also removes the user's
  own menu entry, so the package's names mkc. Seen live on 2026-12-02: GNOME Shell kept the old
  entry's path in memory, and its menu then failed with "Program not found in $PATH".

## GNOME: after the screen locks

Seen live twice on 2026-12-02 with GNOME 50: GNOME ended mkc's session as its screen locked.
mkc started again, and then waited forever, saying so nowhere but `mkc status`. No request of
mkc's reached the portal.

The cause: ashpd keeps one D-Bus connection for the whole process, and a task on the tokio
runtime that opened it serves it. The desktop backend runs on a runtime of its own, which ends
with the session. The first start opened the connection there, so the connection died with it,
and every later start waited on a dead connection. A test that asks the portal from one
runtime, ends it, and asks from another reproduces it.

- The agent now opens that connection on its own runtime, which lasts as long as mkc, before
  the first start (`portal::connect`). `crates/platform-linux/tests/portal_connection.rs`
  checks this on a desktop: `cargo test -p mkc-platform-linux -- --ignored`.
- On a desktop that asks for permission (the portals of GNOME and KDE), mkc starts again only
  once the screen has stayed unlocked for 3 s: a locked screen shows no dialog, and GNOME 50
  asks at every start.
- After 20 s of waiting at a start, mkc's log says what it waits for.
- After 2 min without an answer, mkc gives up on that start. It closes every portal request and
  session it has open, which ends any dialog they show, and tries again after its usual pause.
  `mkc reload` while it waits does the same at once. The closing itself gives up after 10 s.
- A Quit from the tray while mkc waits is logged.
- **Flathub** needs more:
  - autostart through the Background portal instead of a systemd unit;
  - the sandbox's paths for mkc's socket;
  - a public repository to build from.

## CI and the release workflow

- **The `package` job** builds the release files on every CI run. It checks:
  - the checksums;
  - each `.deb`'s control file and contents, with `desktop-file-validate` and
    `appstreamcli validate`;
  - each `.rpm`'s listing.
- **The `winget` job** validates the manifests on Windows, if the runner has winget.
- **The smoke test on Windows** reads the executable's version information through Windows. It
  checks that installing the service lists mkc among the installed apps, and that removing it
  takes the entry away.
- **The `Release` workflow**:
  - A tag such as `v1.0.0` runs CI in full.
  - It checks that the tag matches the version in `Cargo.toml`.
  - It drafts a GitHub release with the files, marked as a prerelease for a version with a
    suffix, to be read over and published by hand.

## Still to do

- **Signing the Windows executables**. The free routes, as of December 2026:
  - **SignPath Foundation** signs open-source projects for free, as its own publisher. It wants:
    - every component under an OSI-approved license, without commercial dual-licensing;
    - a release already out;
    - a verifiable reputation.

    Slint, which draws the settings window, is used under its royalty-free license. That
    license is neither OSI-approved nor free of a commercial option, which most likely rules
    mkc out as it stands.
  - **The Microsoft Store** registers individual developers for free, after an ID check. It
    signs the MSIX packages it distributes, but only copies installed from the Store. The
    service mode fits MSIX poorly.
  - **Paid**: Azure Artifact Signing, for individuals in the US or Canada; or an OV certificate.
- **Submitting to winget**, once releases are public.
- **A Flatpak for Flathub**.

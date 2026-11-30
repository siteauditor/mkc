# Chromium key table

`dom_code_data.inc` is an unmodified copy of Chromium's table of physical keys. Each row maps a
USB HID usage to a Linux evdev code, an XKB keycode, a Windows set-1 scan code, a macOS key code
and a W3C UI Events `code` name.

- Source: <https://chromium.googlesource.com/chromium/src/+/845c035d8e010c31f1b85dead6bf3915cd6ee0d3/ui/events/keycodes/dom/dom_code_data.inc>
- Revision: `845c035d8e010c31f1b85dead6bf3915cd6ee0d3` on `main`, committed 2026-11-30
- License: BSD-3-Clause, reproduced in [`LICENSE`](LICENSE), Chromium's top-level license at the
  same revision

`cargo xtask gen-keys` turns it into `crates/proto/src/keys/generated.rs`, and CI runs
`cargo xtask gen-keys --check` to keep the two in step. To update, download the file at a newer
revision, record that revision here, run `cargo xtask gen-keys` and review the diff.

The macOS column is not used. Release binaries embed data derived from this file, so their
license notices must include `LICENSE`.

//! `cargo xtask gen-keys`: turns Chromium's `dom_code_data.inc` into the key tables in
//! `crates/proto/src/keys/generated.rs`.

use std::collections::HashSet;
use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::workspace_root;

const INPUT: &str = "third_party/chromium/dom_code_data.inc";
const OUTPUT: &str = "crates/proto/src/keys/generated.rs";

/// One `DOM_CODE(usb, evdev, xkb, win, mac, code, id)` row.
struct Row {
    usb: u32,
    evdev: u16,
    xkb: u16,
    win: u16,
    code: Option<String>,
    id: String,
}

/// A row that made it into the tables, with its Rust constant name.
struct Key {
    usb: u32,
    evdev: u16,
    win: u16,
    code: Option<String>,
    name: String,
}

pub fn run(check: bool) -> Result<()> {
    let root = workspace_root();
    let source =
        std::fs::read_to_string(root.join(INPUT)).with_context(|| format!("reading {INPUT}"))?;
    let keys = select(parse(&source)?)?;
    let generated = rustfmt(&render(&keys)?)?;
    let path = root.join(OUTPUT);
    if check {
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        ensure!(
            current == generated,
            "{OUTPUT} is out of date; run `cargo xtask gen-keys`"
        );
        println!("{OUTPUT} is up to date ({} keys)", keys.len());
    } else {
        std::fs::write(&path, generated).with_context(|| format!("writing {OUTPUT}"))?;
        println!("wrote {OUTPUT} ({} keys)", keys.len());
    }
    Ok(())
}

fn parse(source: &str) -> Result<Vec<Row>> {
    // Dropping `//` comments also drops the commented-out rows. Some rows span two lines.
    let text = source
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n");
    let mut rows = Vec::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find("DOM_CODE(") {
        let args = &rest[start + "DOM_CODE(".len()..];
        let end = args.find(')').context("unterminated DOM_CODE(")?;
        let fields: Vec<&str> = args[..end].split(',').map(str::trim).collect();
        let [usb, evdev, xkb, win, _mac, code, id] = fields[..] else {
            bail!("expected 7 fields in DOM_CODE({})", &args[..end]);
        };
        let code = match code {
            "NULL" => None,
            quoted => Some(
                quoted
                    .strip_prefix('"')
                    .and_then(|code| code.strip_suffix('"'))
                    .with_context(|| format!("{id}: code {quoted} is neither NULL nor quoted"))?
                    .to_owned(),
            ),
        };
        rows.push(Row {
            usb: hex(usb)?,
            evdev: hex16(evdev)?,
            xkb: hex16(xkb)?,
            win: hex16(win)?,
            code,
            id: id.to_owned(),
        });
        rest = &args[end..];
    }
    ensure!(!rows.is_empty(), "no DOM_CODE rows in {INPUT}");
    Ok(rows)
}

fn hex(field: &str) -> Result<u32> {
    let digits = field
        .strip_prefix("0x")
        .with_context(|| format!("{field} is not a hex literal"))?;
    u32::from_str_radix(digits, 16).with_context(|| format!("{field} is not a hex literal"))
}

fn hex16(field: &str) -> Result<u16> {
    u16::try_from(hex(field)?).with_context(|| format!("{field} does not fit 16 bits"))
}

/// Keeps the rows that are real HID usages and map to something, names them, and checks the
/// invariants the generated lookups rely on.
fn select(rows: Vec<Row>) -> Result<Vec<Key>> {
    let mut seen_usages = HashSet::new();
    let mut seen_evdev = HashSet::new();
    let mut seen_win = HashSet::new();
    let mut seen_codes = HashSet::new();
    let mut seen_names = HashSet::new();
    let mut keys = Vec::new();
    for row in rows {
        // HidUsage derives XKB keycodes as evdev + 8 instead of storing them.
        let expected_xkb = if row.evdev == 0 {
            0
        } else {
            u32::from(row.evdev) + 8
        };
        ensure!(
            u32::from(row.xkb) == expected_xkb,
            "{}: XKB keycode {:#06x} is not evdev + 8; the generator needs an XKB table",
            row.id,
            row.xkb
        );
        // Page 0 holds Chromium's own pseudo-keys, which no device sends.
        let is_usage = row.usb >> 16 != 0;
        let maps_to_something = row.evdev != 0 || row.win != 0 || row.code.is_some();
        if !is_usage || !maps_to_something {
            continue;
        }
        let name = const_name(&row);
        ensure!(
            seen_usages.insert(row.usb),
            "{name}: duplicate usage {:#x}",
            row.usb
        );
        ensure!(
            row.evdev == 0 || seen_evdev.insert(row.evdev),
            "{name}: duplicate evdev code {:#x}",
            row.evdev
        );
        ensure!(
            row.win == 0 || seen_win.insert(row.win),
            "{name}: duplicate Windows scan code {:#x}",
            row.win
        );
        if let Some(code) = &row.code {
            ensure!(seen_codes.insert(code.clone()), "duplicate code {code}");
        }
        ensure!(
            seen_names.insert(name.clone()),
            "duplicate constant name {name}"
        );
        keys.push(Key {
            usb: row.usb,
            evdev: row.evdev,
            win: row.win,
            code: row.code,
            name,
        });
    }
    keys.sort_by_key(|key| key.usb);
    Ok(keys)
}

/// The constant's name: the `code` in SCREAMING_SNAKE_CASE, or Chromium's identifier for the
/// few keys that have no `code`.
fn const_name(row: &Row) -> String {
    let name = match &row.code {
        Some(code) => screaming_snake(code),
        None => row.id.clone(),
    };
    // Chromium's identifier misspells MINIMUM.
    if name == "BRIGHTNESS_MINIMIUM" {
        "BRIGHTNESS_MINIMUM".to_owned()
    } else {
        name
    }
}

fn screaming_snake(camel: &str) -> String {
    let mut out = String::new();
    let mut previous: Option<char> = None;
    for c in camel.chars() {
        let starts_word = c.is_ascii_uppercase()
            && previous.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit());
        if starts_word {
            out.push('_');
        }
        out.push(c.to_ascii_uppercase());
        previous = Some(c);
    }
    out
}

fn render(keys: &[Key]) -> Result<String, fmt::Error> {
    let mut out = String::new();
    writeln!(
        out,
        "// @generated by `cargo xtask gen-keys` from {INPUT}, a BSD-3-Clause"
    )?;
    writeln!(
        out,
        "// file from Chromium; third_party/chromium/README.md records its revision."
    )?;
    writeln!(out, "// Do not edit by hand.")?;
    writeln!(out)?;
    writeln!(out, "use super::HidUsage;")?;
    writeln!(out)?;
    writeln!(out, "impl HidUsage {{")?;
    for key in keys {
        writeln!(out, "    /// {}", describe(key))?;
        writeln!(
            out,
            "    pub const {}: Self = Self({});",
            key.name,
            usage_literal(key.usb)
        )?;
    }
    writeln!(out, "}}")?;
    writeln!(out)?;
    writeln!(out, "/// Every key in the table, in ascending usage order.")?;
    writeln!(out, "pub(super) static ALL: [HidUsage; {}] = [", keys.len())?;
    for key in keys {
        writeln!(out, "    HidUsage::{},", key.name)?;
    }
    writeln!(out, "];")?;

    let mut by_evdev: Vec<&Key> = keys.iter().filter(|key| key.evdev != 0).collect();
    by_evdev.sort_by_key(|key| key.evdev);
    let mut by_win: Vec<&Key> = keys.iter().filter(|key| key.win != 0).collect();
    by_win.sort_by_key(|key| key.win);
    let with_code = || {
        keys.iter()
            .filter_map(|key| Some((key, key.code.as_deref()?)))
    };

    lookup(
        &mut out,
        "const fn evdev_to_usage(code: u16) -> Option<HidUsage>",
        "code",
        by_evdev
            .iter()
            .map(|key| (format!("{:#06x}", key.evdev), constant(key))),
    )?;
    lookup(
        &mut out,
        "const fn usage_to_evdev(usage: HidUsage) -> Option<u16>",
        "usage",
        keys.iter()
            .filter(|key| key.evdev != 0)
            .map(|key| (constant(key), format!("{:#06x}", key.evdev))),
    )?;
    lookup(
        &mut out,
        "const fn win_to_usage(scancode: u16) -> Option<HidUsage>",
        "scancode",
        by_win
            .iter()
            .map(|key| (format!("{:#06x}", key.win), constant(key))),
    )?;
    lookup(
        &mut out,
        "const fn usage_to_win(usage: HidUsage) -> Option<u16>",
        "usage",
        keys.iter()
            .filter(|key| key.win != 0)
            .map(|key| (constant(key), format!("{:#06x}", key.win))),
    )?;
    lookup(
        &mut out,
        "const fn usage_to_code(usage: HidUsage) -> Option<&'static str>",
        "usage",
        with_code().map(|(key, code)| (constant(key), format!("{code:?}"))),
    )?;
    lookup(
        &mut out,
        "fn code_to_usage(code: &str) -> Option<HidUsage>",
        "code",
        with_code().map(|(key, code)| (format!("{code:?}"), constant(key))),
    )?;
    Ok(out)
}

/// Writes `pub(super) <signature> { Some(match <scrutinee> { ..arms, _ => return None }) }`.
fn lookup(
    out: &mut String,
    signature: &str,
    scrutinee: &str,
    arms: impl Iterator<Item = (String, String)>,
) -> fmt::Result {
    writeln!(out)?;
    writeln!(out, "pub(super) {signature} {{")?;
    writeln!(out, "    Some(match {scrutinee} {{")?;
    for (pattern, value) in arms {
        writeln!(out, "        {pattern} => {value},")?;
    }
    writeln!(out, "        _ => return None,")?;
    writeln!(out, "    }})")?;
    writeln!(out, "}}")
}

fn constant(key: &Key) -> String {
    format!("HidUsage::{}", key.name)
}

fn usage_literal(usb: u32) -> String {
    format!("0x{:04x}_{:04x}", usb >> 16, usb & 0xffff)
}

fn describe(key: &Key) -> String {
    let mut mappings = Vec::new();
    if key.evdev != 0 {
        mappings.push(format!("evdev {:#06x}", key.evdev));
    }
    if key.win != 0 {
        mappings.push(format!("Windows {:#06x}", key.win));
    }
    let mappings = if mappings.is_empty() {
        "no evdev or Windows code".to_owned()
    } else {
        mappings.join(", ")
    };
    match &key.code {
        Some(code) => format!("`{code}`: {mappings}."),
        None => format!("No UI Events `code`; {mappings}."),
    }
}

/// Formats the generated source exactly as `cargo fmt` would, so `--check` and CI's format
/// check agree.
fn rustfmt(source: &str) -> Result<String> {
    let mut child = Command::new("rustfmt")
        .args(["--edition", "2024", "--emit", "stdout"])
        .current_dir(workspace_root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("running rustfmt (install it with `rustup component add rustfmt`)")?;
    child
        .stdin
        .take()
        .context("rustfmt has no stdin")?
        .write_all(source.as_bytes())?;
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "rustfmt rejected the generated code"
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::{parse, screaming_snake, select};

    #[test]
    fn names_follow_ui_events_codes() {
        assert_eq!(screaming_snake("KeyA"), "KEY_A");
        assert_eq!(screaming_snake("Digit1"), "DIGIT1");
        assert_eq!(screaming_snake("F12"), "F12");
        assert_eq!(screaming_snake("NumpadParenLeft"), "NUMPAD_PAREN_LEFT");
        assert_eq!(screaming_snake("LaunchApp1"), "LAUNCH_APP1");
    }

    #[test]
    fn parses_wrapped_and_commented_rows() {
        let source = r#"
            DOM_CODE(0x000010, 0x0000, 0x0000, 0x0000, 0xffff, "Hyper", HYPER),
            DOM_CODE(0x070004, 0x001e, 0x0026, 0x001e, 0x0000, "KeyA", US_A),
            //DOM_CODE(0x070032, 0x0000, 0x0000, 0x0000, 0xffff, NULL, INTL_HASH),
            DOM_CODE(0x01009b, 0x024f, 0x0257, 0x0000, 0xffff, NULL,
                     DO_NOT_DISTURB), // System Do Not Disturb
        "#;
        let keys = select(parse(source).unwrap()).unwrap();
        let names: Vec<&str> = keys.iter().map(|key| key.name.as_str()).collect();
        assert_eq!(names, ["DO_NOT_DISTURB", "KEY_A"]);
    }

    #[test]
    fn rejects_an_xkb_column_that_is_not_evdev_plus_8() {
        let source = r#"DOM_CODE(0x070004, 0x001e, 0x0027, 0x001e, 0x0000, "KeyA", US_A),"#;
        assert!(select(parse(source).unwrap()).is_err());
    }
}

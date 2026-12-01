//! Starting mkc at sign-in, finding it on `PATH`, and listing it among the installed apps: values
//! under `HKEY_CURRENT_USER`, which need no administrator, or for every user under
//! `HKEY_LOCAL_MACHINE`, which does.

use std::path::Path;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, LPARAM, WIN32_ERROR, WPARAM};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
    REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW,
    RegDeleteKeyW, RegDeleteValueW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use windows::core::{HSTRING, PCWSTR, w};

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
/// mkc's entry among the installed apps, which Settings and winget read.
const UNINSTALL: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\mkc");
const ENVIRONMENT: PCWSTR = w!("Environment");
/// Where the PATH of every user lives.
const MACHINE_ENVIRONMENT: PCWSTR =
    w!(r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment");

/// An open registry key, closed on drop.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key was opened by `open` and is closed once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn check(error: WIN32_ERROR, what: &str) -> Result<()> {
    error.ok().with_context(|| what.to_owned())
}

/// Opens, creating if need be, a key under `HKEY_CURRENT_USER`.
fn open(path: PCWSTR) -> Result<Key> {
    open_in(HKEY_CURRENT_USER, path)
}

fn open_in(root: HKEY, path: PCWSTR) -> Result<Key> {
    let mut key = HKEY::default();
    // SAFETY: `path` is a valid string, and `key` a live HKEY for the call to fill in.
    let error = unsafe {
        RegCreateKeyExW(
            root,
            path,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    check(error, "opening a registry key")?;
    Ok(Key(key))
}

/// A string value and its type, or `None` if the value does not exist.
fn read(key: &Key, name: &str) -> Result<Option<(String, REG_VALUE_TYPE)>> {
    let name = HSTRING::from(name);
    let (mut kind, mut size) = (REG_VALUE_TYPE::default(), 0u32);
    // SAFETY: a null buffer asks for the value's type and size.
    let error =
        unsafe { RegQueryValueExW(key.0, &name, None, Some(&mut kind), None, Some(&mut size)) };
    if error == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(error, "reading a registry value")?;
    let mut data = vec![0u16; (size as usize).div_ceil(2)];
    // SAFETY: `data` holds at least `size` bytes.
    let error = unsafe {
        RegQueryValueExW(
            key.0,
            &name,
            None,
            Some(&mut kind),
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    check(error, "reading a registry value")?;
    data.truncate(size as usize / 2);
    while data.last() == Some(&0) {
        data.pop();
    }
    Ok(Some((String::from_utf16_lossy(&data), kind)))
}

fn write(key: &Key, name: &str, value: &str, kind: REG_VALUE_TYPE) -> Result<()> {
    let units: Vec<u16> = value.encode_utf16().chain([0]).collect();
    let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    // SAFETY: `bytes` is a NUL-terminated UTF-16 string, as the value type requires.
    let error = unsafe { RegSetValueExW(key.0, &HSTRING::from(name), None, kind, Some(&bytes)) };
    check(error, "writing a registry value")
}

fn write_number(key: &Key, name: &str, value: u32) -> Result<()> {
    // SAFETY: the bytes are a DWORD, as the value type requires.
    let error = unsafe {
        RegSetValueExW(
            key.0,
            &HSTRING::from(name),
            None,
            REG_DWORD,
            Some(&value.to_le_bytes()),
        )
    };
    check(error, "writing a registry value")
}

/// How mkc appears among Windows' installed apps.
pub struct Listing<'a> {
    pub version: &'a str,
    pub publisher: &'a str,
    /// The installed executable, whose icon the list shows.
    pub executable: &'a Path,
    /// The command that removes mkc, which Settings runs.
    pub uninstall: &'a str,
}

/// Lists mkc among this user's installed apps, or with `machine` among every user's, which takes
/// an administrator.
pub fn list_installed(machine: bool, listing: &Listing<'_>) -> Result<()> {
    let root = if machine {
        HKEY_LOCAL_MACHINE
    } else {
        HKEY_CURRENT_USER
    };
    let key = open_in(root, UNINSTALL)?;
    write(&key, "DisplayName", "mkc", REG_SZ)?;
    write(&key, "DisplayVersion", listing.version, REG_SZ)?;
    write(&key, "Publisher", listing.publisher, REG_SZ)?;
    write(
        &key,
        "DisplayIcon",
        &format!("{},0", listing.executable.display()),
        REG_SZ,
    )?;
    if let Some(dir) = listing.executable.parent() {
        write(&key, "InstallLocation", &dir.display().to_string(), REG_SZ)?;
    }
    write(&key, "UninstallString", listing.uninstall, REG_SZ)?;
    write(&key, "QuietUninstallString", listing.uninstall, REG_SZ)?;
    // Nothing to change or repair: there is one file, which installing again replaces.
    write_number(&key, "NoModify", 1)?;
    write_number(&key, "NoRepair", 1)?;
    if let Ok(metadata) = std::fs::metadata(listing.executable) {
        let kilobytes = u32::try_from(metadata.len().div_ceil(1024)).unwrap_or(u32::MAX);
        write_number(&key, "EstimatedSize", kilobytes)?;
    }
    Ok(())
}

/// Takes mkc off the installed apps of this user, or with `machine` of every user; false if it
/// was not listed.
pub fn unlist_installed(machine: bool) -> Result<bool> {
    let root = if machine {
        HKEY_LOCAL_MACHINE
    } else {
        HKEY_CURRENT_USER
    };
    // SAFETY: the path is a valid string; the key has values only, no subkeys.
    let error = unsafe { RegDeleteKeyW(root, UNINSTALL) };
    if error == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    check(error, "removing mkc from the installed apps")?;
    Ok(true)
}

/// Whether the value existed before it was deleted.
fn delete(key: &Key, name: &str) -> Result<bool> {
    // SAFETY: the name is a valid string.
    let error = unsafe { RegDeleteValueW(key.0, &HSTRING::from(name)) };
    if error == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    check(error, "deleting a registry value")?;
    Ok(true)
}

/// Runs `command` at each sign-in of this user.
pub fn set_run_value(name: &str, command: &str) -> Result<()> {
    write(&open(RUN)?, name, command, REG_SZ)
}

/// The command that runs at sign-in under `name`, if any.
pub fn run_value(name: &str) -> Result<Option<String>> {
    Ok(read(&open(RUN)?, name)?.map(|(command, _)| command))
}

/// Stops running `name` at sign-in; false if it was not set up.
pub fn remove_run_value(name: &str) -> Result<bool> {
    delete(&open(RUN)?, name)
}

/// Adds `dir` to this user's `PATH`, for new shells.
pub fn add_to_user_path(dir: &Path) -> Result<()> {
    add_to_path(&open(ENVIRONMENT)?, dir)
}

/// Adds `dir` to the PATH of every user, which takes an administrator.
pub fn add_to_machine_path(dir: &Path) -> Result<()> {
    add_to_path(&open_in(HKEY_LOCAL_MACHINE, MACHINE_ENVIRONMENT)?, dir)
}

/// Removes `dir` from the PATH of every user; false if it was not there.
pub fn remove_from_machine_path(dir: &Path) -> Result<bool> {
    remove_from_path(&open_in(HKEY_LOCAL_MACHINE, MACHINE_ENVIRONMENT)?, dir)
}

fn add_to_path(key: &Key, dir: &Path) -> Result<()> {
    let (path, kind) = read(key, "Path")?.unwrap_or((String::new(), REG_EXPAND_SZ));
    let dir = dir.display().to_string();
    if entries(&path).any(|entry| same_dir(entry, &dir)) {
        return Ok(());
    }
    let updated = if path.trim().is_empty() {
        dir
    } else {
        format!("{};{dir}", path.trim_end_matches(';'))
    };
    write(key, "Path", &updated, kind)?;
    announce_environment_change();
    Ok(())
}

/// Removes `dir` from this user's `PATH`; false if it was not there.
pub fn remove_from_user_path(dir: &Path) -> Result<bool> {
    remove_from_path(&open(ENVIRONMENT)?, dir)
}

fn remove_from_path(key: &Key, dir: &Path) -> Result<bool> {
    let Some((path, kind)) = read(key, "Path")? else {
        return Ok(false);
    };
    let dir = dir.display().to_string();
    let kept: Vec<&str> = entries(&path)
        .filter(|entry| !same_dir(entry, &dir))
        .collect();
    if kept.len() == entries(&path).count() {
        return Ok(false);
    }
    write(key, "Path", &kept.join(";"), kind)?;
    announce_environment_change();
    Ok(true)
}

fn entries(path: &str) -> impl Iterator<Item = &str> {
    path.split(';').filter(|entry| !entry.trim().is_empty())
}

fn same_dir(entry: &str, dir: &str) -> bool {
    entry
        .trim()
        .trim_end_matches('\\')
        .eq_ignore_ascii_case(dir.trim_end_matches('\\'))
}

/// Tells Explorer, and the shells it starts, that the environment changed.
fn announce_environment_change() {
    // SAFETY: the string is a valid NUL-terminated literal, read during the call.
    let _ = unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(ENVIRONMENT.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            5000,
            None,
        )
    };
}

#[cfg(test)]
mod tests {
    use super::{entries, same_dir};

    #[test]
    fn path_entries_compare_as_windows_does() {
        let path = r"C:\Windows;;C:\Users\a\AppData\Local\Programs\mkc\;";
        assert_eq!(entries(path).count(), 2);
        assert!(same_dir(
            r"c:\users\a\appdata\local\programs\MKC\",
            r"C:\Users\a\AppData\Local\Programs\mkc"
        ));
    }
}

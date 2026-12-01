//! mkc's Start menu shortcut, which opens its settings window: for this user, or with the
//! service for everyone.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize, IPersistFile,
};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    ShellLink,
};
use windows::core::{GUID, HSTRING, Interface};

/// The shortcut's file, in this user's Start menu or, with `everyone`, in all users'.
pub fn path(everyone: bool) -> Result<PathBuf> {
    let folder: &GUID = if everyone {
        &FOLDERID_CommonPrograms
    } else {
        &FOLDERID_Programs
    };
    // SAFETY: the GUID is one of Windows' known folders; the path is freed below.
    let dir = unsafe { SHGetKnownFolderPath(folder, KF_FLAG_DEFAULT, None) }
        .context("finding the Start menu")?;
    // SAFETY: Windows returned a NUL-terminated string.
    let text = unsafe { dir.to_string() };
    // SAFETY: the path was allocated by Windows with CoTaskMemAlloc and is freed once.
    unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(dir.0.cast())) };
    Ok(PathBuf::from(text?).join("mkc.lnk"))
}

/// Writes the shortcut, opening `executable`'s settings window with its icon.
pub fn create(everyone: bool, executable: &Path) -> Result<PathBuf> {
    let path = path(everyone)?;
    create_at(&path, executable)?;
    Ok(path)
}

/// Writes a shortcut at `path` that opens `executable`'s settings window.
fn create_at(path: &Path, executable: &Path) -> Result<()> {
    with_com(|| {
        // SAFETY: COM is initialised on this thread; the class is Windows' own.
        let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
            .context("making a shortcut")?;
        let target = HSTRING::from(executable.as_os_str());
        // SAFETY: the link is a live COM object; the strings outlive the calls.
        unsafe {
            link.SetPath(&target)?;
            link.SetArguments(&HSTRING::from("settings"))?;
            link.SetDescription(&HSTRING::from(
                "Share one mouse, keyboard and clipboard across machines",
            ))?;
            link.SetIconLocation(&target, 0)?;
        }
        let file: IPersistFile = link.cast().context("saving the shortcut")?;
        // SAFETY: the file object is the link's; the path outlives the call.
        unsafe { file.Save(&HSTRING::from(path.as_os_str()), true) }
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    })
}

/// Deletes the shortcut, if there is one; true if there was.
pub fn remove(everyone: bool) -> Result<bool> {
    let path = path(everyone)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("deleting {}", path.display())),
    }
}

fn with_com<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    // SAFETY: initialises COM for this thread, undone below when it succeeded.
    let initialised = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let result = work();
    if initialised {
        // SAFETY: pairs the successful initialisation, after every COM object is gone.
        unsafe { CoUninitialize() };
    }
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_shortcut_is_written_where_asked() {
        let dir = std::env::temp_dir().join(format!("mkc-shortcut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("mkc.lnk");
        let executable = std::env::current_exe().unwrap();
        super::create_at(&link, &executable).unwrap();
        // A shell link file begins with its header size, 0x4C.
        let bytes = std::fs::read(&link).unwrap();
        assert_eq!(&bytes[..4], &[0x4C, 0, 0, 0]);
        // The Start menu folders are found.
        assert!(super::path(false).unwrap().ends_with("mkc.lnk"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

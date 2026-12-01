//! The system's own folders, asked of Windows rather than read from environment variables,
//! which a user can set for their own processes, elevated ones included.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::core::GUID;

fn known(folder: &GUID, name: &str) -> Result<PathBuf> {
    // SAFETY: the GUID is one of Windows' known folders; Windows allocates the path, freed below
    // with CoTaskMemFree.
    let path = unsafe { SHGetKnownFolderPath(folder, KF_FLAG_DEFAULT, None) }
        .with_context(|| format!("finding the {name} folder"))?;
    // SAFETY: Windows returned a NUL-terminated string.
    let text = unsafe { path.as_wide() }.to_vec();
    // SAFETY: the path was allocated by Windows with CoTaskMemAlloc and is freed once.
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    Ok(PathBuf::from(OsString::from_wide(&text)))
}

/// `C:\Program Files`, or wherever this Windows keeps its programs.
pub fn program_files() -> Result<PathBuf> {
    known(&FOLDERID_ProgramFiles, "Program Files")
}

/// `C:\ProgramData`, where programs keep their files for every user.
pub fn program_data() -> Result<PathBuf> {
    known(&FOLDERID_ProgramData, "ProgramData")
}

/// `C:\Windows\System32`, where Windows' own programs are.
pub fn system32() -> Result<PathBuf> {
    let mut buffer = [0u16; 512];
    // SAFETY: the buffer's length is passed with it.
    let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    ensure!(
        length > 0 && length < buffer.len(),
        "finding Windows' system folder"
    );
    Ok(PathBuf::from(OsString::from_wide(&buffer[..length])))
}

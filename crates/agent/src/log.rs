//! The agent's log: standard error in a terminal, or a file when the agent runs in the
//! background, with UTC timestamps there. A file that grows past 1 MiB is set aside as
//! `agent.log.1` when the agent next starts, or past 8 MiB while it runs.

use std::cell::Cell;
use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

/// A log file larger than this is set aside at the next start.
const ROTATE_AT: u64 = 1 << 20;
/// A log file larger than this is set aside at once, so that a flood of lines cannot fill the
/// disk: two files of this size at most.
const ROTATE_RUNNING_AT: u64 = 8 << 20;

static FILE: OnceLock<Mutex<Open>> = OnceLock::new();

/// The open log file, where it is, and about how much it holds.
struct Open {
    file: File,
    path: PathBuf,
    size: u64,
}
static START: OnceLock<Instant> = OnceLock::new();

thread_local! {
    /// Set while this thread writes to the log file.
    static WRITING: Cell<bool> = const { Cell::new(false) };
}

/// Marks this thread as writing to the log file until dropped, by a panic too.
struct Writing;

impl Writing {
    /// `None` if this thread is writing already: it panicked there, and the panic hook, which
    /// logs, must not wait for the lock this thread holds.
    fn start() -> Option<Self> {
        (!WRITING.replace(true)).then_some(Self)
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        WRITING.set(false);
    }
}

/// From now on, logs each panic's message as well, for a background agent has no terminal to
/// show it.
pub fn panics() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info: &PanicHookInfo<'_>| {
        log(format!("mkc {}", info.to_string().replace('\n', " ")));
        default_hook(info);
    }));
}

/// Writes the log to `path` from now on.
pub fn to_file(path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    if fs::metadata(path).is_ok_and(|metadata| metadata.len() > ROTATE_AT) {
        set_aside(path);
    }
    let file = open(path)?;
    let size = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    let _ = FILE.set(Mutex::new(Open {
        file,
        path: path.to_owned(),
        size,
    }));
    Ok(())
}

fn open(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening the log {}", path.display()))
}

/// Renames the log at `path` to `path.1`, replacing an older one.
fn set_aside(path: &Path) {
    let mut older = path.as_os_str().to_owned();
    older.push(".1");
    let _ = fs::rename(path, older);
}

/// Logs a line: to the file, stamped with the UTC time, or to standard error, stamped with the
/// seconds since the agent started.
pub fn log(message: impl Display) {
    match FILE.get() {
        Some(file) => {
            let Some(_writing) = Writing::start() else {
                return;
            };
            let mut open = file.lock().unwrap_or_else(PoisonError::into_inner);
            let line = format!("{} {message}\n", utc_now());
            if open.size + line.len() as u64 > ROTATE_RUNNING_AT {
                set_aside(&open.path);
                if let Ok(file) = self::open(&open.path) {
                    open.file = file;
                    open.size = 0;
                }
            }
            if open.file.write_all(line.as_bytes()).is_ok() {
                open.size += line.len() as u64;
            }
        }
        None => {
            let elapsed = START.get_or_init(Instant::now).elapsed();
            eprintln!("[{:>8.3}] {message}", elapsed.as_secs_f64());
        }
    }
}

fn utc_now() -> String {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    utc(since.as_secs(), since.subsec_millis())
}

/// A Unix time as `2026-12-01T09:30:05.123Z`.
fn utc(seconds: u64, millis: u32) -> String {
    let days = (seconds / 86_400) as i64;
    let of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    )
}

/// The proleptic Gregorian date of a day count since 1970-01-01, by Howard Hinnant's
/// `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::{Writing, utc};

    #[test]
    fn a_thread_writing_the_log_does_not_wait_for_itself() {
        let outer = Writing::start().expect("not writing yet");
        assert!(Writing::start().is_none());
        drop(outer);
        assert!(Writing::start().is_some());
    }

    #[test]
    fn unix_times_read_as_utc() {
        assert_eq!(utc(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc(951_782_400, 7), "2000-02-29T00:00:00.007Z");
        assert_eq!(utc(1_796_085_005, 123), "2026-12-01T00:30:05.123Z");
    }
}

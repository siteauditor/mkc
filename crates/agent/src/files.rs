//! Copied files between the engine and the desktop. The desktop backends know copied files only
//! as their paths, one a line; peers exchange them as a [`Bundle`] of their contents. This sits
//! between the two: it packs the files a read finds into a bundle, and unpacks a peer's bundle
//! into a staging folder for the app that pastes it. Both run on blocking threads of their own,
//! so a large copy never holds up input, which shares the channels.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use mkc_proto::bundle::{self, Bundle, Entry, Kind};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::platform::{Command, Event, Platform};

/// Staging folders older than this are removed when a new one is made.
const KEEP: Duration = Duration::from_secs(24 * 3600);

/// Wraps `platform`, so that copied files travel as bundles. With `system`, for mkc run by the
/// Windows service, files are read and written as the user at the desktop.
pub fn adapt(platform: Platform, system: bool) -> Platform {
    adapt_with(platform, system, None)
}

/// [`adapt`], unpacking pasted files under `staging`.
pub fn adapt_at(platform: Platform, staging: PathBuf) -> Platform {
    adapt_with(platform, false, Some(staging))
}

/// [`adapt`], unpacking under `staging` when given.
fn adapt_with(platform: Platform, system: bool, staging: Option<PathBuf>) -> Platform {
    let Platform {
        commands: to_desktop,
        events: mut from_desktop,
        monitors,
        done,
    } = platform;
    let (commands, mut from_engine) = unbounded_channel::<Command>();
    let (to_engine, events) = unbounded_channel::<Event>();
    // Reads of copied files, with their limits; pastes of a peer's files.
    let reads: Arc<Mutex<HashMap<u32, usize>>> = Arc::default();
    let pastes: Arc<Mutex<HashSet<u64>>> = Arc::default();
    // The bundle unpacked last, which pastes of the same copy reuse.
    let last: Arc<Mutex<Option<Unpacked>>> = Arc::default();

    let (engine_reads, engine_pastes) = (Arc::clone(&reads), Arc::clone(&pastes));
    tokio::spawn(async move {
        while let Some(command) = from_engine.recv().await {
            match command {
                Command::ReadClipboard {
                    read,
                    ref format,
                    limit,
                    ..
                } if format == bundle::FORMAT => {
                    lock(&engine_reads).insert(read, limit);
                    let _ = to_desktop.send(command);
                }
                Command::Paste {
                    paste,
                    data: Some(data),
                } if lock(&engine_pastes).remove(&paste) => {
                    let (to_desktop, staging) = (to_desktop.clone(), staging.clone());
                    let last = Arc::clone(&last);
                    tokio::spawn(async move {
                        let unpacked = tokio::task::spawn_blocking(move || {
                            unpack_once(&last, &data, || match staging {
                                Some(staging) => unpack(&data, &staging),
                                None => as_user(system, |staging| unpack(&data, staging)),
                            })
                        })
                        .await;
                        let data = match unpacked {
                            Ok(Ok(paths)) => Some(paths_text(&paths)),
                            Ok(Err(err)) => {
                                crate::log(format!("could not unpack the pasted files: {err:#}"));
                                None
                            }
                            Err(_) => None,
                        };
                        let _ = to_desktop.send(Command::Paste { paste, data });
                    });
                }
                command => {
                    if let Command::Paste { paste, .. } = &command {
                        lock(&engine_pastes).remove(paste);
                    }
                    let _ = to_desktop.send(command);
                }
            }
        }
    });

    tokio::spawn(async move {
        while let Some(event) = from_desktop.recv().await {
            match event {
                Event::ClipboardRead { read, data } => {
                    let limit = lock(&reads).remove(&read);
                    match (limit, data) {
                        (Some(limit), Ok(paths)) => {
                            pack_later(&to_engine, read, &paths, limit, system);
                        }
                        (_, data) => {
                            let _ = to_engine.send(Event::ClipboardRead { read, data });
                        }
                    }
                }
                Event::PasteWanted { paste, format } => {
                    if format == bundle::FORMAT {
                        lock(&pastes).insert(paste);
                    }
                    let _ = to_engine.send(Event::PasteWanted { paste, format });
                }
                event => {
                    let _ = to_engine.send(event);
                }
            }
        }
    });

    Platform {
        commands,
        events,
        monitors,
        done,
    }
}

/// A bundle unpacked, known by its hash and length, and the paths of what it holds.
struct Unpacked {
    hash: u64,
    length: usize,
    paths: Vec<PathBuf>,
}

/// The paths of `data` unpacked: those of the last bundle unpacked if it is the same and still
/// there, or else what `unpack` makes. Apps paste the same copy again and again, as file
/// managers do each time they check whether they can paste; each would otherwise get a new copy
/// of every file. One unpacks at a time, so pastes that arrive together share one folder.
fn unpack_once(
    last: &Mutex<Option<Unpacked>>,
    data: &[u8],
    unpack: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<Vec<PathBuf>> {
    let mut last = lock(last);
    let hash = {
        let mut hasher = DefaultHasher::new();
        data.hash(&mut hasher);
        hasher.finish()
    };
    if let Some(done) = last.as_ref()
        && done.hash == hash
        && done.length == data.len()
        && done.paths.iter().all(|path| path.exists())
    {
        return Ok(done.paths.clone());
    }
    let paths = unpack()?;
    *last = Some(Unpacked {
        hash,
        length: data.len(),
        paths: paths.clone(),
    });
    Ok(paths)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Packs the files at `paths`, one a line, on a thread of its own, and reports the bundle as
/// read `read`.
fn pack_later(
    to_engine: &UnboundedSender<Event>,
    read: u32,
    paths: &[u8],
    limit: usize,
    system: bool,
) {
    let paths: Vec<PathBuf> = String::from_utf8_lossy(paths)
        .lines()
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect();
    let to_engine = to_engine.clone();
    tokio::spawn(async move {
        let packed =
            tokio::task::spawn_blocking(move || as_user(system, |_| pack(&paths, limit))).await;
        let data = match packed {
            Ok(Ok(bundle)) => Ok(bundle),
            Ok(Err(err)) => Err(format!("{err:#}")),
            Err(err) => Err(err.to_string()),
        };
        let _ = to_engine.send(Event::ClipboardRead { read, data });
    });
}

/// Paths, one a line, as backends take them.
fn paths_text(paths: &[PathBuf]) -> Vec<u8> {
    paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes()
}

/// The files and folders at `paths`, and all they hold, as a bundle of at most `limit` bytes.
/// Links are left out: they could lead anywhere.
pub fn pack(paths: &[PathBuf], limit: usize) -> Result<Vec<u8>> {
    let mut bundle = Bundle::default();
    let mut size = 0usize;
    for path in paths {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .with_context(|| format!("{} has no name to give it", path.display()))?;
        add(&mut bundle, path, name.to_owned(), &mut size, limit)?;
    }
    ensure!(!bundle.entries.is_empty(), "nothing copied could be read");
    bundle.check().map_err(|err| anyhow::anyhow!("{err}"))?;
    Ok(bundle.encode())
}

fn add(
    bundle: &mut Bundle,
    path: &Path,
    name: String,
    size: &mut usize,
    limit: usize,
) -> Result<()> {
    let metadata =
        std::fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if metadata.is_symlink() {
        return Ok(());
    }
    ensure!(
        bundle.entries.len() < bundle::MAX_ENTRIES,
        "more than {} files were copied",
        bundle::MAX_ENTRIES
    );
    if metadata.is_dir() {
        bundle.entries.push(Entry {
            path: name.clone(),
            kind: Kind::Folder,
        });
        let mut children: Vec<_> = std::fs::read_dir(path)
            .with_context(|| format!("listing {}", path.display()))?
            .filter_map(Result::ok)
            .collect();
        children.sort_by_key(std::fs::DirEntry::file_name);
        for child in children {
            let Some(child_name) = child.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            add(
                bundle,
                &child.path(),
                format!("{name}/{child_name}"),
                size,
                limit,
            )?;
        }
        return Ok(());
    }
    let length = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    *size = size.saturating_add(length);
    if *size > limit {
        bail!(
            "the copied files are larger than the {} MB clipboard limit",
            limit >> 20
        );
    }
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    bundle.entries.push(Entry {
        path: name,
        kind: Kind::File(data),
    });
    Ok(())
}

/// Unpacks `data` into a new folder under `staging`, and returns the paths of what was copied,
/// for the pasting app to copy from. Folders older than a day go first.
pub fn unpack(data: &[u8], staging: &Path) -> Result<Vec<PathBuf>> {
    let bundle = Bundle::decode(data).map_err(|err| anyhow::anyhow!("{err}"))?;
    if let Ok(old) = std::fs::read_dir(staging) {
        for entry in old.filter_map(Result::ok) {
            let stale = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| {
                    SystemTime::now()
                        .duration_since(modified)
                        .is_ok_and(|age| age > KEEP)
                });
            if stale {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let folder = staging.join(stamp.to_string());
    std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
    for entry in &bundle.entries {
        let path = entry
            .path
            .split('/')
            .fold(folder.clone(), |path, part| path.join(part));
        match &entry.kind {
            Kind::Folder => std::fs::create_dir_all(&path)
                .with_context(|| format!("creating {}", path.display()))?,
            Kind::File(data) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
                std::fs::write(&path, data)
                    .with_context(|| format!("writing {}", path.display()))?;
            }
        }
    }
    Ok(bundle.tops().iter().map(|top| folder.join(top)).collect())
}

/// Runs `work` with the folder pasted files wait in for the app that pastes them. With `system`,
/// for mkc run by the Windows service as the system account, it runs as the user at the desktop
/// and with that user's folder: files the user copies or pastes then reach no further than the
/// user could.
fn as_user<T>(system: bool, work: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    #[cfg(windows)]
    if system {
        return mkc_platform_windows::security::as_session_user(|local| {
            work(&local.join("mkc").join("files"))
        })?;
    }
    let _ = system;
    work(&staging()?)
}

/// Where pasted files wait for the app that pastes them: this user's cache.
fn staging() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        Ok(mkc_platform_windows::folders::local_app_data()?
            .join("mkc")
            .join("files"))
    }
    #[cfg(not(windows))]
    {
        Ok(std::env::var_os("XDG_CACHE_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
            .unwrap_or_else(std::env::temp_dir)
            .join("mkc")
            .join("files"))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use mkc_proto::bundle::FORMAT;
    use tokio::sync::mpsc::unbounded_channel;

    use super::{adapt_with, pack, unpack};
    use crate::platform::{Command, Event, Platform};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mkc-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copied_files_and_folders_unpack_as_they_were() {
        let from = scratch("from");
        std::fs::write(from.join("report.txt"), "the report").unwrap();
        std::fs::create_dir_all(from.join("photos/2026")).unwrap();
        std::fs::write(from.join("photos/2026/a.jpg"), [0xFF, 0xD8, 0x00]).unwrap();
        let data = pack(&[from.join("report.txt"), from.join("photos")], 1 << 20).unwrap();
        let to = scratch("to");
        let tops = unpack(&data, &to).unwrap();
        assert_eq!(tops.len(), 2);
        assert_eq!(std::fs::read_to_string(&tops[0]).unwrap(), "the report");
        assert_eq!(
            std::fs::read(tops[1].join("2026/a.jpg")).unwrap(),
            [0xFF, 0xD8, 0x00]
        );
        // Too large for the limit: refused, with the limit named.
        let err = pack(&[from.join("report.txt")], 4).unwrap_err();
        assert!(format!("{err:#}").contains("limit"), "{err:#}");
        std::fs::remove_dir_all(from).unwrap();
        std::fs::remove_dir_all(to).unwrap();
    }

    #[tokio::test]
    async fn the_adapter_packs_reads_and_unpacks_pastes() {
        let from = scratch("adapter-from");
        std::fs::write(from.join("notes.md"), "# notes").unwrap();
        let staging = scratch("adapter-staging");
        let (desktop_commands, mut commands_seen) = unbounded_channel();
        let (desktop_events, events_in) = unbounded_channel();
        let (_done_tx, done) = tokio::sync::oneshot::channel();
        let mut platform = adapt_with(
            Platform {
                commands: desktop_commands,
                events: events_in,
                monitors: Vec::new(),
                done,
            },
            false,
            Some(staging.clone()),
        );
        // A peer fetches the files copied here: the desktop gives paths, the engine a bundle.
        platform
            .commands
            .send(Command::ReadClipboard {
                read: 3,
                token: 1,
                format: FORMAT.into(),
                limit: 1 << 20,
            })
            .unwrap();
        assert!(matches!(
            commands_seen.recv().await,
            Some(Command::ReadClipboard { read: 3, .. })
        ));
        desktop_events
            .send(Event::ClipboardRead {
                read: 3,
                data: Ok(from
                    .join("notes.md")
                    .to_string_lossy()
                    .into_owned()
                    .into_bytes()),
            })
            .unwrap();
        let bundle = match platform.events.recv().await {
            Some(Event::ClipboardRead {
                read: 3,
                data: Ok(bundle),
            }) => bundle,
            other => panic!("{other:?}"),
        };
        // An app here pastes a peer's files: the engine gives a bundle, the desktop paths.
        desktop_events
            .send(Event::PasteWanted {
                paste: 8,
                format: FORMAT.into(),
            })
            .unwrap();
        assert!(matches!(
            platform.events.recv().await,
            Some(Event::PasteWanted { paste: 8, .. })
        ));
        platform
            .commands
            .send(Command::Paste {
                paste: 8,
                data: Some(bundle.clone()),
            })
            .unwrap();
        let paths = match commands_seen.recv().await {
            Some(Command::Paste {
                paste: 8,
                data: Some(paths),
            }) => String::from_utf8(paths).unwrap(),
            other => panic!("{other:?}"),
        };
        assert!(paths.starts_with(&*staging.to_string_lossy()), "{paths}");
        assert_eq!(std::fs::read_to_string(&paths).unwrap(), "# notes");
        // The same copy pasted again: the files unpacked already, not another copy of them.
        desktop_events
            .send(Event::PasteWanted {
                paste: 9,
                format: FORMAT.into(),
            })
            .unwrap();
        platform.events.recv().await.unwrap();
        platform
            .commands
            .send(Command::Paste {
                paste: 9,
                data: Some(bundle),
            })
            .unwrap();
        let again = match commands_seen.recv().await {
            Some(Command::Paste {
                paste: 9,
                data: Some(paths),
            }) => String::from_utf8(paths).unwrap(),
            other => panic!("{other:?}"),
        };
        assert_eq!(again, paths);
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 1);
        // Anything else passes straight through.
        platform.commands.send(Command::Leave).unwrap();
        assert_eq!(commands_seen.recv().await, Some(Command::Leave));
        std::fs::remove_dir_all(from).unwrap();
        std::fs::remove_dir_all(staging).unwrap();
    }
}

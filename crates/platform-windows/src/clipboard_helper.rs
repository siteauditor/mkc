//! The clipboard through a helper process that runs as the signed-in user.
//!
//! Windows hides most clipboard formats across integrity levels (User Interface Privilege
//! Isolation). A process at another level than the app that copied sees plain text and bitmaps,
//! but no file lists, no HTML and no PNG. Apps reading what such a process offers are limited the
//! same way. mkc's service runs its agent as the system account, so the agent leaves the clipboard
//! to `mkc clipboard-helper`, started as the user signed in to its session, at their apps' level.
//! Remote Desktop does the same with rdpclip.
//!
//! The two talk over the helper's standard input and output. Each message is a frame: its length
//! as four little-endian bytes, then the message in postcard. The helper is the user's process,
//! so the agent treats what it says as untrusted: frames are bounded, and formats are checked
//! against the ones mkc knows.

use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use mkc_proto::message::format;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::clipboard::{self, ClipboardChange, ClipboardListener, Notice};

/// The largest frame: the largest copy mkc moves, with room for the message around it.
const FRAME_LIMIT: usize = (64 << 20) + 4096;
/// The longest problem the helper may report, in bytes.
const PROBLEM_LIMIT: usize = 1000;

/// The wire formats the helper may name.
const KNOWN: [&str; 4] = [
    format::TEXT,
    format::HTML,
    format::PNG,
    mkc_proto::bundle::FORMAT,
];

/// What the agent asks of the helper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToHelper {
    /// Fill the clipboard with a peer's copy in these wire formats.
    Offer(Vec<String>),
    /// Answer render `paste` with the peer's data, or fail it.
    Paste {
        paste: u64,
        #[serde(with = "serde_bytes")]
        data: Option<Vec<u8>>,
    },
    /// Read change `sequence` in the wire `format`, up to `limit` bytes.
    Read {
        read: u32,
        sequence: u32,
        format: String,
        limit: u64,
    },
}

/// What the helper reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromHelper {
    /// Another app, or mkc, changed the clipboard.
    Change {
        own: bool,
        sensitive: bool,
        sequence: u32,
        formats: Vec<String>,
        unread: Option<String>,
    },
    /// An app pastes mkc's offer in this wire format: the peer's data is wanted.
    Render { paste: u64, format: String },
    /// Something went wrong.
    Problem(String),
    /// A read's data, or why it failed.
    Read {
        read: u32,
        #[serde(with = "serde_bytes")]
        data: Option<Vec<u8>>,
        error: Option<String>,
    },
}

/// Writes `message` as a frame.
fn write_frame<T: Serialize>(output: &mut impl Write, message: &T) -> Result<()> {
    let payload = postcard::to_stdvec(message).context("encoding a message")?;
    let length = u32::try_from(payload.len()).context("a message too large to send")?;
    output.write_all(&length.to_le_bytes())?;
    output.write_all(&payload)?;
    output.flush()?;
    Ok(())
}

/// Reads the next frame, or `None` at the end of the stream.
fn read_frame<T: DeserializeOwned>(input: &mut impl Read) -> Result<Option<T>> {
    let mut length = [0u8; 4];
    match input.read_exact(&mut length) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err).context("reading a message"),
    }
    let length = usize::try_from(u32::from_le_bytes(length)).unwrap_or(usize::MAX);
    if length > FRAME_LIMIT {
        bail!("a message of {length} bytes, more than mkc ever sends");
    }
    let mut payload = vec![0u8; length];
    input
        .read_exact(&mut payload)
        .context("reading a message")?;
    postcard::from_bytes(&payload)
        .map(Some)
        .context("a malformed message")
}

/// The helper's side: runs the clipboard and answers the agent, until `input` ends.
pub fn serve(input: impl Read, output: impl Write + Send + 'static) -> Result<()> {
    let (listener, notices) = ClipboardListener::start()?;
    let output = Arc::new(Mutex::new(BufWriter::new(output)));
    let send = {
        let output = Arc::clone(&output);
        move |message: &FromHelper| -> bool {
            let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
            write_frame(&mut *output, message).is_ok()
        }
    };
    let notice_send = send.clone();
    std::thread::Builder::new()
        .name("mkc-helper-notices".into())
        .spawn(move || {
            while let Ok(notice) = notices.recv() {
                let message = match notice {
                    Notice::Change(ClipboardChange {
                        own,
                        sensitive,
                        sequence,
                        formats,
                        unread,
                    }) => FromHelper::Change {
                        own,
                        sensitive,
                        sequence,
                        formats: formats.into_iter().map(String::from).collect(),
                        unread,
                    },
                    Notice::Render { paste, format } => FromHelper::Render {
                        paste,
                        format: format.to_owned(),
                    },
                    Notice::Problem(problem) => FromHelper::Problem(problem),
                };
                if !notice_send(&message) {
                    break;
                }
            }
        })
        .context("starting the helper's notice thread")?;
    let mut input = BufReader::new(input);
    while let Some(request) = read_frame::<ToHelper>(&mut input)? {
        match request {
            ToHelper::Offer(formats) => {
                if let Err(err) = listener.offer(formats) {
                    send(&FromHelper::Problem(format!("{err:#}")));
                }
            }
            ToHelper::Paste { paste, data } => listener.paste(paste, data),
            ToHelper::Read {
                read,
                sequence,
                format,
                limit,
            } => {
                let send = send.clone();
                std::thread::Builder::new()
                    .name("mkc-helper-read".into())
                    .spawn(move || {
                        let limit = usize::try_from(limit).unwrap_or(usize::MAX).min(64 << 20);
                        let (data, error) = match clipboard::read(sequence, &format, limit) {
                            Ok(data) => (Some(data), None),
                            Err(err) => (None, Some(format!("{err:#}"))),
                        };
                        send(&FromHelper::Read { read, data, error });
                    })
                    .context("starting a clipboard read")?;
            }
        }
    }
    Ok(())
}

/// The agent's side of a helper: sends it requests; what it reports arrives on the receiver
/// [`Helper::connect`] returns, checked.
pub struct Helper {
    input: Mutex<Box<dyn Write + Send>>,
    /// The helper's process, ended when this drops.
    child: Option<crate::service::Child>,
}

impl Helper {
    /// Starts `executable clipboard-helper` as the user signed in to `session`.
    pub fn start_as_user(session: u32, executable: &Path) -> Result<(Self, Receiver<FromHelper>)> {
        let (child, input, output) =
            crate::service::start_as_user_piped(session, executable, "clipboard-helper")
                .context("starting the clipboard helper as the signed-in user")?;
        let (mut helper, reports) = Self::connect(input, output);
        helper.child = Some(child);
        Ok((helper, reports))
    }

    /// Talks to a helper over `input`, its standard input, and `output`, its standard output.
    /// The receiver ends when the helper does, or says something malformed.
    pub fn connect(
        input: impl Write + Send + 'static,
        output: impl Read + Send + 'static,
    ) -> (Self, Receiver<FromHelper>) {
        let (reports_tx, reports) = mpsc::channel();
        // Without the thread, the receiver ends at once, as for a helper that stopped.
        let _ = std::thread::Builder::new()
            .name("mkc-helper-reports".into())
            .spawn(move || {
                let mut output = BufReader::new(output);
                loop {
                    match read_frame::<FromHelper>(&mut output) {
                        Ok(Some(report)) => {
                            if let Some(report) = checked(report)
                                && reports_tx.send(report).is_err()
                            {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            let _ = reports_tx.send(FromHelper::Problem(format!(
                                "the clipboard helper said something malformed: {err:#}"
                            )));
                            break;
                        }
                    }
                }
            });
        let helper = Self {
            input: Mutex::new(Box::new(BufWriter::new(input))),
            child: None,
        };
        (helper, reports)
    }

    fn send(&self, request: &ToHelper) -> Result<()> {
        let mut input = self.input.lock().unwrap_or_else(PoisonError::into_inner);
        write_frame(&mut *input, request).context("the clipboard helper stopped")
    }

    /// Fills the clipboard with a peer's copy in these wire formats.
    pub fn offer(&self, formats: Vec<String>) -> Result<()> {
        self.send(&ToHelper::Offer(formats))
    }

    /// Answers [`FromHelper::Render`] `paste` with the peer's data, or fails it.
    pub fn paste(&self, paste: u64, data: Option<Vec<u8>>) {
        let _ = self.send(&ToHelper::Paste { paste, data });
    }

    /// Asks for change `sequence` in the wire `format`; the answer is a [`FromHelper::Read`].
    pub fn read(&self, read: u32, sequence: u32, format: &str, limit: usize) -> Result<()> {
        self.send(&ToHelper::Read {
            read,
            sequence,
            format: format.to_owned(),
            limit: u64::try_from(limit).unwrap_or(u64::MAX),
        })
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if let Some(child) = &self.child {
            child.kill();
        }
    }
}

/// A report with only formats mkc knows, and a problem of bounded length; `None` for a render
/// in a format mkc never offers.
fn checked(report: FromHelper) -> Option<FromHelper> {
    let known = |format: &str| KNOWN.contains(&format);
    Some(match report {
        FromHelper::Change {
            own,
            sensitive,
            sequence,
            formats,
            unread,
        } => FromHelper::Change {
            own,
            sensitive,
            sequence,
            formats: formats.into_iter().filter(|format| known(format)).collect(),
            unread: unread.map(bounded),
        },
        FromHelper::Render { paste, format } => {
            if !known(&format) {
                return None;
            }
            FromHelper::Render { paste, format }
        }
        FromHelper::Problem(problem) => FromHelper::Problem(bounded(problem)),
        FromHelper::Read { read, data, error } => FromHelper::Read {
            read,
            data,
            error: error.map(bounded),
        },
    })
}

fn bounded(mut text: String) -> String {
    if text.len() > PROBLEM_LIMIT {
        let mut end = PROBLEM_LIMIT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{FromHelper, ToHelper, checked, read_frame, write_frame};

    #[test]
    fn frames_round_trip_and_large_ones_are_refused() {
        let mut wire = Vec::new();
        let request = ToHelper::Paste {
            paste: 7,
            data: Some(b"data".to_vec()),
        };
        write_frame(&mut wire, &request).unwrap();
        write_frame(&mut wire, &ToHelper::Offer(vec!["text/html".into()])).unwrap();
        let mut input = wire.as_slice();
        assert_eq!(read_frame::<ToHelper>(&mut input).unwrap(), Some(request));
        assert!(matches!(
            read_frame::<ToHelper>(&mut input).unwrap(),
            Some(ToHelper::Offer(_))
        ));
        assert_eq!(read_frame::<ToHelper>(&mut input).unwrap(), None);
        let huge = u32::MAX.to_le_bytes();
        assert!(read_frame::<ToHelper>(&mut huge.as_slice()).is_err());
        assert!(read_frame::<ToHelper>(&mut [1, 0, 0, 0, 0xFF].as_slice()).is_err());
    }

    #[test]
    fn a_helpers_reports_are_checked() {
        let change = checked(FromHelper::Change {
            own: false,
            sensitive: false,
            sequence: 3,
            formats: vec![
                "text/plain;charset=utf-8".into(),
                "application/x-evil".into(),
            ],
            unread: Some("x".repeat(5000)),
        });
        let Some(FromHelper::Change {
            formats, unread, ..
        }) = change
        else {
            panic!("{change:?}");
        };
        assert_eq!(formats, ["text/plain;charset=utf-8"]);
        assert!(unread.unwrap().len() < 1100);
        assert_eq!(
            checked(FromHelper::Render {
                paste: 1,
                format: "application/x-evil".into()
            }),
            None
        );
    }
}

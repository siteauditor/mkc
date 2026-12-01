//! Copied files as they travel: a bundle of folders and files, each by its path relative to
//! where the copy was made, as the clipboard format [`FORMAT`]. A whole bundle travels as one
//! clipboard transfer, so it is bounded by the clipboard's size limit.
//!
//! Paths come from another machine, so a decoded bundle is checked before any of it is written:
//! each path is relative, its parts are plain names that every OS mkc runs on accepts, and
//! nothing is named twice.

use serde::{Deserialize, Serialize};

/// The clipboard format of copied files, on the wire.
pub const FORMAT: &str = "application/x-mkc-files";
/// The most entries a bundle may hold.
pub const MAX_ENTRIES: usize = 10_000;
/// The longest path, in bytes.
pub const MAX_PATH_BYTES: usize = 1024;

/// Copied folders and files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bundle {
    pub entries: Vec<Entry>,
}

/// One folder or file, by its path with `/` between parts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Folder,
    File(#[serde(with = "serde_bytes")] Vec<u8>),
}

/// Why a bundle cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid(pub String);

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Invalid {}

impl Bundle {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).unwrap_or_default()
    }

    /// The bundle in `data`, checked.
    pub fn decode(data: &[u8]) -> Result<Self, Invalid> {
        let bundle: Self =
            postcard::from_bytes(data).map_err(|err| Invalid(format!("not a bundle: {err}")))?;
        bundle.check()?;
        Ok(bundle)
    }

    /// Checks that every path is safe to write under a folder of mkc's choosing.
    pub fn check(&self) -> Result<(), Invalid> {
        if self.entries.is_empty() {
            return Err(Invalid("the bundle holds nothing".into()));
        }
        if self.entries.len() > MAX_ENTRIES {
            return Err(Invalid(format!("more than {MAX_ENTRIES} files")));
        }
        let mut seen: Vec<String> = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            check_path(&entry.path)?;
            // Windows' and macOS' file systems ignore case: two names one case apart collide.
            let folded = entry.path.to_lowercase();
            if seen.contains(&folded) {
                return Err(Invalid(format!("{} is in the bundle twice", entry.path)));
            }
            seen.push(folded);
        }
        Ok(())
    }

    /// The paths at the top: what was copied, rather than what its folders hold.
    pub fn tops(&self) -> Vec<&str> {
        let mut tops: Vec<&str> = Vec::new();
        for entry in &self.entries {
            let top = entry.path.split('/').next().unwrap_or_default();
            if !tops.contains(&top) {
                tops.push(top);
            }
        }
        tops
    }
}

/// Names Windows keeps for devices, whatever their extension.
const RESERVED: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

fn check_path(path: &str) -> Result<(), Invalid> {
    let bad = |why: &str| Err(Invalid(format!("the path {path:?} {why}")));
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return bad("is empty or too long");
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return bad("leaves its folder");
        }
        if part
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        {
            return bad("holds a character some systems refuse");
        }
        if part.ends_with(' ') || part.ends_with('.') {
            return bad("ends in a space or a dot, which Windows drops");
        }
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if RESERVED.contains(&stem.as_str()) {
            return bad("is a name Windows keeps for a device");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Bundle, Entry, Kind};

    fn bundle(paths: &[&str]) -> Bundle {
        Bundle {
            entries: paths
                .iter()
                .map(|path| Entry {
                    path: (*path).to_owned(),
                    kind: Kind::File(b"x".to_vec()),
                })
                .collect(),
        }
    }

    #[test]
    fn bundles_round_trip_and_name_their_tops() {
        let mut copied = bundle(&["report.pdf", "photos/a.jpg", "photos/b.jpg"]);
        copied.entries.insert(
            1,
            Entry {
                path: "photos".into(),
                kind: Kind::Folder,
            },
        );
        let decoded = Bundle::decode(&copied.encode()).unwrap();
        assert_eq!(decoded, copied);
        assert_eq!(decoded.tops(), ["report.pdf", "photos"]);
    }

    #[test]
    fn paths_that_escape_or_trouble_a_system_are_refused() {
        for path in [
            "../etc/passwd",
            "/etc/passwd",
            "a//b",
            "C:\\Windows\\x",
            "c:x",
            "a/./b",
            "nul.txt",
            "COM1",
            "trailing.",
            "trailing ",
            "new\nline",
            "",
        ] {
            assert!(
                Bundle::decode(&bundle(&[path]).encode()).is_err(),
                "{path:?}"
            );
        }
        assert!(Bundle::decode(&bundle(&["a.txt", "A.TXT"]).encode()).is_err());
        assert!(Bundle::decode(&Bundle::default().encode()).is_err());
        assert!(Bundle::decode(b"\xff\xff").is_err());
        assert!(Bundle::decode(&bundle(&["notes/2026/plan.md", "Ünïcode ✓.txt"]).encode()).is_ok());
    }
}

//! The report `mkc probe` prints: what the operating system offers mkc for input capture,
//! injection and clipboard sharing.

use std::fmt;

use serde::Serialize;

/// Everything one probe run found, grouped into sections such as "Portals" or "Displays".
#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub sections: Vec<Section>,
}

/// A titled group of findings.
#[derive(Debug, Serialize)]
pub struct Section {
    pub title: String,
    pub entries: Vec<Entry>,
}

/// One finding: a named item, how it bears on mkc, and what was found.
#[derive(Debug, Serialize)]
pub struct Entry {
    pub name: String,
    pub status: Status,
    pub value: String,
}

/// How a finding bears on mkc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Present and usable.
    Ok,
    /// Present, with a limitation worth knowing.
    Warn,
    /// Absent.
    Missing,
    /// Context, neither good nor bad.
    Info,
}

impl Report {
    /// Starts a section and returns it for filling.
    pub fn section(&mut self, title: impl Into<String>) -> &mut Section {
        let index = self.sections.len();
        self.sections.push(Section {
            title: title.into(),
            entries: Vec::new(),
        });
        &mut self.sections[index]
    }
}

impl Section {
    /// Adds a finding.
    pub fn entry(
        &mut self,
        status: Status,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> &mut Self {
        self.entries.push(Entry {
            name: name.into(),
            status,
            value: value.into(),
        });
        self
    }
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Missing => "missing",
            Status::Info => "",
        }
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, section) in self.sections.iter().enumerate() {
            if index > 0 {
                writeln!(f)?;
            }
            writeln!(f, "{}", section.title)?;
            let width = section
                .entries
                .iter()
                .map(|entry| entry.name.chars().count())
                .max()
                .unwrap_or(0);
            for entry in &section.entries {
                let line = format!(
                    "  {:<7} {:<width$}  {}",
                    entry.status.label(),
                    entry.name,
                    entry.value
                );
                writeln!(f, "{}", line.trim_end())?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Report, Status};

    #[test]
    fn text_output_aligns_names() {
        let mut report = Report::default();
        report
            .section("Portals")
            .entry(Status::Ok, "RemoteDesktop", "v2")
            .entry(Status::Warn, "InputCapture", "v1");
        report.section("Devices").entry(Status::Info, "uinput", "");
        let expected = "\
Portals
  ok      RemoteDesktop  v2
  warn    InputCapture   v1

Devices
          uinput
";
        assert_eq!(report.to_string(), expected);
    }
}

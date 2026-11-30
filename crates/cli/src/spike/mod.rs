//! `mkc spike`: hands-on experiments with this OS's input and clipboard interfaces, run on a real
//! desktop by a person who approves dialogs and watches the results.

use clap::ValueEnum;
use mkc_core::layout::Edge;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{Spike, run};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Spike, run};

/// A desktop edge, as a command-line value.
#[derive(Clone, Copy, ValueEnum)]
pub enum EdgeArg {
    Left,
    Right,
    Top,
    Bottom,
}

impl From<EdgeArg> for Edge {
    fn from(edge: EdgeArg) -> Self {
        match edge {
            EdgeArg::Left => Edge::Left,
            EdgeArg::Right => Edge::Right,
            EdgeArg::Top => Edge::Top,
            EdgeArg::Bottom => Edge::Bottom,
        }
    }
}

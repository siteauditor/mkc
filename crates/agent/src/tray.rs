//! The tray icon, on desktops that have a tray: its colour and tooltip follow the agent's state,
//! and its menu opens the settings window or stops the agent.

use mkc_core::tray::{Pick, Tone};
use tokio::sync::mpsc;

use crate::log;

pub struct Tray {
    #[cfg(target_os = "linux")]
    icon: mkc_platform_linux::tray::Tray,
    #[cfg(windows)]
    icon: mkc_platform_windows::tray::Tray,
    picks: mpsc::UnboundedReceiver<Pick>,
    /// mkc runs as the system account, started by its service.
    system: bool,
}

impl Tray {
    /// Shows the icon, or returns `None`, after logging why, where there is no tray. `system`
    /// is mkc started by its Windows service, whose menu has no Quit: the service would start
    /// it again. It also waits for the taskbar, which the sign-in screen has none of.
    pub async fn start(system: bool) -> Option<Self> {
        let (picks_tx, picks) = mpsc::unbounded_channel();
        let (tone, text) = (Tone::Alone, "Starting");
        #[cfg(target_os = "linux")]
        let icon = mkc_platform_linux::tray::Tray::start(tone, text, picks_tx).await;
        #[cfg(windows)]
        let icon = {
            mkc_platform_windows::display::use_physical_pixels();
            mkc_platform_windows::tray::Tray::start(
                tone,
                text,
                Box::new(move |pick| {
                    let _ = picks_tx.send(pick);
                }),
                mkc_platform_windows::tray::TrayOptions {
                    quit: !system,
                    wait_for_taskbar: system,
                },
            )
        };
        #[cfg(not(any(target_os = "linux", windows)))]
        let icon: anyhow::Result<std::convert::Infallible> = {
            let _ = (picks_tx, tone, text);
            Err(anyhow::anyhow!("mkc has no tray for this OS"))
        };
        match icon {
            #[cfg(any(target_os = "linux", windows))]
            Ok(icon) => {
                #[cfg(target_os = "linux")]
                if icon.waiting() {
                    log("the desktop's tray is not there yet: the icon appears once it is");
                }
                Some(Self {
                    icon,
                    picks,
                    system,
                })
            }
            #[cfg(not(any(target_os = "linux", windows)))]
            Ok(never) => match never {},
            Err(err) => {
                log(format!("no tray icon: {err:#}"));
                None
            }
        }
    }

    /// Changes the icon's colour and text.
    pub async fn show(&mut self, tone: Tone, text: &str) {
        #[cfg(target_os = "linux")]
        self.icon.show(tone, text).await;
        #[cfg(windows)]
        self.icon.show(tone, text);
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = (tone, text);
    }

    /// Ticks, or unticks, the menu's item that keeps the pointer on this screen.
    pub async fn set_locked(&mut self, locked: bool) {
        #[cfg(target_os = "linux")]
        self.icon.set_locked(locked).await;
        #[cfg(windows)]
        self.icon.set_locked(locked);
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = locked;
    }

    /// Whether mkc runs as the system account, started by its service.
    pub fn system(&self) -> bool {
        self.system
    }

    /// The next item the user picks in the menu.
    pub async fn picked(&mut self) -> Pick {
        match self.picks.recv().await {
            Some(pick) => pick,
            None => std::future::pending().await,
        }
    }
}

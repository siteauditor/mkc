//! The tray icon, on desktops that have a tray: its colour and tooltip follow the agent's state,
//! and its menu can stop the agent.

use mkc_core::tray::Tone;
use tokio::sync::mpsc;

use crate::log;

pub struct Tray {
    #[cfg(target_os = "linux")]
    icon: mkc_platform_linux::tray::Tray,
    #[cfg(windows)]
    icon: mkc_platform_windows::tray::Tray,
    quit: mpsc::UnboundedReceiver<()>,
}

impl Tray {
    /// Shows the icon, or returns `None`, after logging why, where there is no tray.
    pub async fn start() -> Option<Self> {
        let (quit_tx, quit) = mpsc::unbounded_channel();
        let (tone, text) = (Tone::Alone, "Starting");
        #[cfg(target_os = "linux")]
        let icon = mkc_platform_linux::tray::Tray::start(tone, text, quit_tx).await;
        #[cfg(windows)]
        let icon = {
            mkc_platform_windows::display::use_physical_pixels();
            mkc_platform_windows::tray::Tray::start(
                tone,
                text,
                Box::new(move || {
                    let _ = quit_tx.send(());
                }),
            )
        };
        #[cfg(not(any(target_os = "linux", windows)))]
        let icon: anyhow::Result<std::convert::Infallible> = {
            let _ = (quit_tx, tone, text);
            Err(anyhow::anyhow!("mkc has no tray for this OS"))
        };
        match icon {
            #[cfg(any(target_os = "linux", windows))]
            Ok(icon) => Some(Self { icon, quit }),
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

    /// Resolves when the user picks Quit.
    pub async fn quit_requested(&mut self) {
        if self.quit.recv().await.is_none() {
            std::future::pending::<()>().await;
        }
    }
}

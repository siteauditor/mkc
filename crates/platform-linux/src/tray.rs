//! The tray icon on Linux: a StatusNotifierItem, which KDE, Ubuntu's GNOME and most other desktops
//! show. Stock GNOME shows none without an extension, and mkc works the same without it.

use anyhow::{Context, Result};
use ksni::menu::{CheckmarkItem, StandardItem};
use ksni::{Category, Icon, MenuItem, ToolTip, TrayMethods};
use mkc_core::tray::{Pick, Tone, icon_rgba};
use tokio::sync::mpsc;

/// What the icon shows, and where its menu's picks go.
struct Item {
    tone: Tone,
    text: String,
    /// Whether the pointer is kept on this screen, which the menu ticks.
    locked: bool,
    picks: mpsc::UnboundedSender<Pick>,
}

impl ksni::Tray for Item {
    /// A click opens the settings window; the menu is on the other button.
    const MENU_ON_ACTIVATE: bool = false;

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.picks.send(Pick::Settings);
    }

    fn id(&self) -> String {
        crate::portal::APP_ID.to_owned()
    }

    fn title(&self) -> String {
        "mkc".to_owned()
    }

    fn category(&self) -> Category {
        Category::ApplicationStatus
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        [16, 22, 24, 32, 48]
            .into_iter()
            .map(|size| Icon {
                width: size,
                height: size,
                data: argb(&icon_rgba(self.tone, size as u32)),
            })
            .collect()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "mkc".to_owned(),
            description: self.text.clone(),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: self.text.replace('_', "__"),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Settings…".to_owned(),
                activate: Box::new(|item: &mut Self| {
                    let _ = item.picks.send(Pick::Settings);
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Keep the pointer on this screen".to_owned(),
                checked: self.locked,
                activate: Box::new(|item: &mut Self| {
                    let _ = item.picks.send(Pick::ToggleLock);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                // It starts again at the next sign-in, or with `mkc start`.
                label: "Quit mkc until the next sign-in".to_owned(),
                activate: Box::new(|item: &mut Self| {
                    let _ = item.picks.send(Pick::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// RGBA pixels as the ARGB, most significant byte first, that StatusNotifierItem wants.
fn argb(rgba: &[u8]) -> Vec<u8> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[red, green, blue, alpha]| [alpha, red, green, blue])
        .collect()
}

/// The icon in the tray, until dropped.
pub struct Tray {
    handle: ksni::Handle<Item>,
    waiting: bool,
}

impl Tray {
    /// Shows the icon. Each item picked in its menu goes to `picks`.
    pub async fn start(tone: Tone, text: &str, picks: mpsc::UnboundedSender<Pick>) -> Result<Self> {
        let item = |picks| Item {
            tone,
            text: text.to_owned(),
            locked: false,
            picks,
        };
        match item(picks.clone()).spawn().await {
            Ok(handle) => Ok(Self {
                handle,
                waiting: false,
            }),
            // At login mkc may start before the desktop's tray, which on GNOME is an extension
            // the shell loads a moment later: the icon then appears once the tray does.
            Err(ksni::Error::Watcher(_)) => {
                let handle = item(picks)
                    .assume_sni_available(true)
                    .spawn()
                    .await
                    .context("showing the tray icon")?;
                Ok(Self {
                    handle,
                    waiting: true,
                })
            }
            Err(err) => Err(err).context("showing the tray icon"),
        }
    }

    /// Whether the desktop's tray was missing at the start, so the icon waits for it.
    pub fn waiting(&self) -> bool {
        self.waiting
    }

    /// Ticks, or unticks, the menu's item that keeps the pointer on this screen.
    pub async fn set_locked(&self, locked: bool) {
        self.handle.update(move |item| item.locked = locked).await;
    }

    /// Changes the icon's colour and text.
    pub async fn show(&self, tone: Tone, text: &str) {
        let text = text.to_owned();
        self.handle
            .update(move |item| {
                item.tone = tone;
                item.text = text;
            })
            .await;
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // Asking is enough; waiting for the service to finish is not needed.
        drop(self.handle.shutdown());
    }
}

#[cfg(test)]
mod tests {
    use super::argb;

    #[test]
    fn pixels_become_argb() {
        assert_eq!(argb(&[1, 2, 3, 4, 5, 6, 7, 8]), [4, 1, 2, 3, 8, 5, 6, 7]);
    }
}

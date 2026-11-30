//! The tray icon on Linux: a StatusNotifierItem, which KDE, Ubuntu's GNOME and most other desktops
//! show. Stock GNOME shows none without an extension, and mkc works the same without it.

use anyhow::{Context, Result};
use ksni::menu::StandardItem;
use ksni::{Category, Icon, MenuItem, ToolTip, TrayMethods};
use mkc_core::tray::{Tone, icon_rgba};
use tokio::sync::mpsc;

/// What the icon shows, and where its Quit goes.
struct Item {
    tone: Tone,
    text: String,
    quit: mpsc::UnboundedSender<()>,
}

impl ksni::Tray for Item {
    /// Any click opens the menu, as on Windows: mkc has nothing else to do on a click.
    const MENU_ON_ACTIVATE: bool = true;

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
                label: "Quit mkc".to_owned(),
                activate: Box::new(|item: &mut Self| {
                    let _ = item.quit.send(());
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
}

impl Tray {
    /// Shows the icon. Picking Quit in its menu sends on `quit`.
    pub async fn start(tone: Tone, text: &str, quit: mpsc::UnboundedSender<()>) -> Result<Self> {
        let item = Item {
            tone,
            text: text.to_owned(),
            quit,
        };
        let handle = item.spawn().await.context("showing the tray icon")?;
        Ok(Self { handle })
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

//! Global shortcuts through the GlobalShortcuts portal, as GNOME and KDE offer it: the desktop
//! asks the user once to allow mkc's shortcuts, which they may change in its own settings, and
//! reports each press to mkc wherever the keyboard's focus is.

use anyhow::{Context, Result};
use ashpd::desktop::Session;
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_util::{Stream, StreamExt};
use mkc_proto::HidUsage;

/// A session of mkc's shortcuts, until dropped.
pub struct Shortcuts {
    portal: GlobalShortcuts,
    session: Session<GlobalShortcuts>,
}

/// A shortcut to bind: its ID, what it does, and the keys proposed for it.
pub struct Wanted {
    pub id: String,
    pub description: String,
    pub keys: Vec<HidUsage>,
}

impl Shortcuts {
    pub async fn start() -> Result<Self> {
        super::register_app().await?;
        let portal = GlobalShortcuts::new()
            .await
            .context("the desktop offers no global shortcuts")?;
        let session = portal
            .create_session(Default::default())
            .await
            .context("starting a global shortcuts session")?;
        Ok(Self { portal, session })
    }

    /// Binds `wanted`, replacing what this session bound before. The desktop may ask the user.
    pub async fn bind(&self, wanted: &[Wanted]) -> Result<()> {
        let shortcuts: Vec<NewShortcut> = wanted
            .iter()
            .map(|shortcut| {
                let trigger = trigger(&shortcut.keys);
                NewShortcut::new(shortcut.id.clone(), shortcut.description.clone())
                    .preferred_trigger(trigger.as_deref())
            })
            .collect();
        self.portal
            .bind_shortcuts(&self.session, &shortcuts, None, Default::default())
            .await
            .context("binding the shortcuts")?
            .response()
            .context("the desktop did not bind the shortcuts")?;
        Ok(())
    }

    /// The ID of each shortcut pressed.
    pub async fn activations(&self) -> Result<impl Stream<Item = String> + use<>> {
        Ok(self
            .portal
            .receive_activated()
            .await
            .context("listening for shortcuts")?
            .map(|activated| activated.shortcut_id().to_owned()))
    }

    pub async fn close(&self) -> Result<()> {
        self.session.close().await?;
        Ok(())
    }
}

/// Keys held together, as the shortcuts specification writes a trigger: `CTRL+SHIFT+F12`.
/// `None` for a key it has no name for; the user then picks the keys in the desktop's settings.
pub fn trigger(keys: &[HidUsage]) -> Option<String> {
    let mut parts = Vec::new();
    let mut key = None;
    for usage in keys {
        let part = match *usage {
            HidUsage::CONTROL_LEFT | HidUsage::CONTROL_RIGHT => "CTRL".to_owned(),
            HidUsage::SHIFT_LEFT | HidUsage::SHIFT_RIGHT => "SHIFT".to_owned(),
            HidUsage::ALT_LEFT | HidUsage::ALT_RIGHT => "ALT".to_owned(),
            HidUsage::META_LEFT | HidUsage::META_RIGHT => "LOGO".to_owned(),
            other => {
                key = Some(keysym(other.code()?)?);
                continue;
            }
        };
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    parts.push(key?);
    Some(parts.join("+"))
}

/// The X keysym name of the key with W3C code `code`, for the keys a hotkey is likely to use.
fn keysym(code: &str) -> Option<String> {
    if let Some(letter) = code.strip_prefix("Key") {
        return Some(letter.to_ascii_lowercase());
    }
    if let Some(digit) = code.strip_prefix("Digit") {
        return Some(digit.to_owned());
    }
    if code.starts_with('F') && code[1..].parse::<u8>().is_ok() {
        return Some(code.to_owned());
    }
    Some(
        match code {
            "ScrollLock" => "Scroll_Lock",
            "Pause" => "Pause",
            "Insert" => "Insert",
            "Delete" => "Delete",
            "Home" => "Home",
            "End" => "End",
            "PageUp" => "Page_Up",
            "PageDown" => "Page_Down",
            "ArrowLeft" => "Left",
            "ArrowRight" => "Right",
            "ArrowUp" => "Up",
            "ArrowDown" => "Down",
            "Space" => "space",
            "Enter" => "Return",
            "Escape" => "Escape",
            "Tab" => "Tab",
            "Backquote" => "grave",
            "PrintScreen" => "Print",
            _ => return None,
        }
        .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use mkc_proto::HidUsage;

    use super::trigger;

    #[test]
    fn triggers_read_as_the_shortcuts_specification_writes_them() {
        let f12 = HidUsage::from_code("F12").unwrap();
        assert_eq!(
            trigger(&[HidUsage::CONTROL_LEFT, HidUsage::SHIFT_RIGHT, f12]).as_deref(),
            Some("CTRL+SHIFT+F12")
        );
        assert_eq!(
            trigger(&[HidUsage::SCROLL_LOCK]).as_deref(),
            Some("Scroll_Lock")
        );
        let right = HidUsage::from_code("ArrowRight").unwrap();
        assert_eq!(
            trigger(&[HidUsage::META_LEFT, HidUsage::ALT_LEFT, right]).as_deref(),
            Some("LOGO+ALT+Right")
        );
        // Modifiers alone name no trigger.
        assert_eq!(trigger(&[HidUsage::CONTROL_LEFT]), None);
    }
}

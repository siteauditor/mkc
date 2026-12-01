//! Which keys are modifiers, read from the compositor's keymap. wlroots takes a virtual
//! keyboard's modifier state from the client rather than working it out from its keys, so mkc
//! sends it, and for that needs to know which key sets which modifier in the keymap in use.
//!
//! The keymap is XKB's text format, as xkbcommon writes it: `xkb_keycodes` names each key code
//! (`<LALT> = 64;`), and `xkb_symbols` maps keys to the eight real modifiers
//! (`modifier_map Mod1 { <LALT> };`). Nothing else in it matters here.

use std::collections::HashMap;

/// The real modifiers' masks, in the order X11 numbers them.
const MODIFIERS: [(&str, u32); 8] = [
    ("Shift", 1),
    ("Lock", 2),
    ("Control", 4),
    ("Mod1", 8),
    ("Mod2", 16),
    ("Mod3", 32),
    ("Mod4", 64),
    ("Mod5", 128),
];

/// Each modifier key's XKB keycode and its mask.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModifierMap {
    masks: HashMap<u32, u32>,
}

impl ModifierMap {
    /// Reads the map from a keymap's text.
    pub fn parse(keymap: &str) -> Self {
        let mut codes: HashMap<&str, u32> = HashMap::new();
        let mut masks = HashMap::new();
        // Statements end with ';', and braces nest; a flat scan by statement is enough here.
        for statement in keymap.split(';') {
            let statement = statement.trim();
            // `<NAME> = 64` in xkb_keycodes, possibly after an opening brace on the same line.
            if let Some((name, code)) = statement.rsplit_once('=')
                && let Some(name) = key_name(name)
                && let Ok(code) = code.trim().parse::<u32>()
            {
                codes.insert(name, code);
                continue;
            }
            // `modifier_map Mod1 { <LALT>, <META> }`
            if let Some(rest) = statement
                .find("modifier_map")
                .map(|at| &statement[at + "modifier_map".len()..])
            {
                let Some((modifier, keys)) = rest.split_once('{') else {
                    continue;
                };
                let Some(mask) = MODIFIERS
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(modifier.trim()))
                    .map(|(_, mask)| *mask)
                else {
                    continue;
                };
                for key in keys.trim_end_matches('}').split(',') {
                    if let Some(code) = key_name(key).and_then(|name| codes.get(name)) {
                        *masks.entry(*code).or_insert(0) |= mask;
                    }
                }
            }
        }
        Self { masks }
    }

    /// The modifiers of the standard PC keyboard with a US layout, for the keymap mkc gives a
    /// seat without a keyboard.
    pub fn standard() -> Self {
        let masks = [
            (50, 1),   // left Shift
            (62, 1),   // right Shift
            (66, 2),   // Caps Lock
            (37, 4),   // left Control
            (105, 4),  // right Control
            (64, 8),   // left Alt
            (108, 8),  // right Alt
            (77, 16),  // Num Lock
            (133, 64), // left Super
            (134, 64), // right Super
        ];
        Self {
            masks: masks.into_iter().collect(),
        }
    }

    /// The mask the key with XKB keycode `code` sets, if it is a modifier.
    pub fn mask(&self, code: u32) -> u32 {
        self.masks.get(&code).copied().unwrap_or(0)
    }
}

/// The name inside `<…>`, if `text` is one.
fn key_name(text: &str) -> Option<&str> {
    let text = text.trim();
    let text = text
        .rsplit(|c: char| c.is_whitespace() || c == '{')
        .next()?;
    text.strip_prefix('<')?.strip_suffix('>')
}

#[cfg(test)]
mod tests {
    use super::ModifierMap;

    /// The parts of a keymap xkbcommon writes for a US layout that matter here.
    const KEYMAP: &str = "xkb_keymap {
xkb_keycodes \"(unnamed)\" {
	minimum = 8;
	maximum = 708;
	<ESC>                = 9;
	<LFSH>               = 50;
	<LALT>               = 64;
	<CAPS>               = 66;
	<NMLK>               = 77;
	<RALT>               = 108;
	<LCTL>               = 37;
	<LWIN>               = 133;
	<AC01>               = 38;
	indicator 1 = \"Caps Lock\";
};
xkb_symbols \"(unnamed)\" {
	key <AC01>               {	[               a,               A ] };
	modifier_map Shift { <LFSH> };
	modifier_map Lock { <CAPS> };
	modifier_map Control { <LCTL> };
	modifier_map Mod1 { <LALT>, <META> };
	modifier_map Mod2 { <NMLK> };
	modifier_map Mod4 { <LWIN> };
	modifier_map Mod5 { <RALT> };
};
};";

    #[test]
    fn modifier_keys_map_to_their_masks() {
        let map = ModifierMap::parse(KEYMAP);
        assert_eq!(map.mask(50), 1, "Shift");
        assert_eq!(map.mask(66), 2, "Caps Lock");
        assert_eq!(map.mask(37), 4, "Control");
        assert_eq!(map.mask(64), 8, "left Alt is Mod1");
        assert_eq!(map.mask(77), 16, "Num Lock is Mod2");
        assert_eq!(map.mask(133), 64, "Super is Mod4");
        assert_eq!(map.mask(108), 128, "right Alt is AltGr here");
        assert_eq!(map.mask(38), 0, "A is no modifier");
        assert_eq!(map.mask(9), 0);
    }
}

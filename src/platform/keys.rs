//! Keys with modifiers, as plugins bind them: `"Ctrl+Shift+K"`, `"F5"`, `"Alt+Left"`.
//!
//! Only keys that are the same on every keyboard layout have names: letters, digits, the
//! function and number pad keys, and the named keys below.

/// A key and the modifiers held with it. Ordered, so that sets of them compare cheaply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyChord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// A Windows virtual-key code.
    pub key: u16,
}

const NAMED: &[(&str, u16)] = &[
    ("Space", 0x20),
    ("Enter", 0x0D),
    ("Tab", 0x09),
    ("Backspace", 0x08),
    ("Escape", 0x1B),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("Home", 0x24),
    ("End", 0x23),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("Left", 0x25),
    ("Up", 0x26),
    ("Right", 0x27),
    ("Down", 0x28),
];

const VK_F1: u16 = 0x70;
const VK_NUMPAD0: u16 = 0x60;

impl KeyChord {
    /// Parses names such as `"ctrl+k"`, in any case. Modifiers come first, in any order.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut chord = Self {
            ctrl: false,
            alt: false,
            shift: false,
            key: 0,
        };
        let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
        let key = parts.pop().unwrap_or_default();
        for modifier in parts {
            let flag = match modifier.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => &mut chord.ctrl,
                "alt" => &mut chord.alt,
                "shift" => &mut chord.shift,
                _ => return Err(format!("'{text}': unknown modifier '{modifier}'")),
            };
            if std::mem::replace(flag, true) {
                return Err(format!("'{text}': '{modifier}' is there twice"));
            }
        }
        chord.key = key_code(key).ok_or_else(|| format!("'{text}': unknown key '{key}'"))?;
        Ok(chord)
    }

    /// The canonical name, which [`Self::parse`] reads back.
    pub fn name(&self) -> String {
        let mut name = String::new();
        for (held, modifier) in [
            (self.ctrl, "Ctrl+"),
            (self.alt, "Alt+"),
            (self.shift, "Shift+"),
        ] {
            if held {
                name.push_str(modifier);
            }
        }
        name.push_str(&key_name(self.key));
        name
    }

    pub fn has_modifiers(&self) -> bool {
        self.ctrl || self.alt || self.shift
    }

    pub fn is_system_reserved(&self) -> bool {
        self.alt && !self.ctrl && !self.shift && (self.key == VK_F1 + 3 || self.key == 0x20)
    }

    pub fn is_reserved(&self) -> bool {
        let config = crate::config::get();
        self.is_system_reserved()
            || config.shortcut(*self).is_some()
            || config.menu_shortcut(*self).is_some()
    }
}

fn key_code(name: &str) -> Option<u16> {
    let upper = name.to_ascii_uppercase();
    if let [byte] = upper.as_bytes()
        && byte.is_ascii_alphanumeric()
    {
        return Some(u16::from(*byte));
    }
    if let Some(number) = upper.strip_prefix('F').and_then(|n| n.parse::<u16>().ok())
        && (1..=24).contains(&number)
        && !upper.starts_with("F0")
    {
        return Some(VK_F1 + number - 1);
    }
    if let Some(digit) = upper
        .strip_prefix("NUM")
        .and_then(|n| n.parse::<u16>().ok())
        && digit <= 9
        && upper.len() == 4
    {
        return Some(VK_NUMPAD0 + digit);
    }
    NAMED
        .iter()
        .find(|(named, _)| named.eq_ignore_ascii_case(name))
        .map(|(_, code)| *code)
}

fn key_name(code: u16) -> String {
    match code {
        0x30..=0x39 | 0x41..=0x5A => char::from(code as u8).to_string(),
        VK_NUMPAD0..=0x69 => format!("Num{}", code - VK_NUMPAD0),
        VK_F1..=0x87 => format!("F{}", code - VK_F1 + 1),
        _ => NAMED
            .iter()
            .find(|(_, named)| *named == code)
            .map_or_else(|| format!("0x{code:02X}"), |(name, _)| (*name).to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_named(code: u16) -> bool {
        !key_name(code).starts_with("0x")
    }

    fn parse(text: &str) -> Result<String, String> {
        KeyChord::parse(text).map(|chord| chord.name())
    }

    #[test]
    fn names_round_trip() {
        assert_eq!(parse("ctrl+k"), Ok("Ctrl+K".into()));
        assert_eq!(
            parse(" Shift + alt + CONTROL + pageup "),
            Ok("Ctrl+Alt+Shift+PageUp".into())
        );
        assert_eq!(parse("f5"), Ok("F5".into()));
        assert_eq!(parse("F24"), Ok("F24".into()));
        assert_eq!(parse("num7"), Ok("Num7".into()));
        assert_eq!(parse("7"), Ok("7".into()));
        assert_eq!(parse("Alt+Left"), Ok("Alt+Left".into()));
        for code in 0..=0xFF {
            let chord = KeyChord {
                ctrl: true,
                alt: false,
                shift: true,
                key: code,
            };
            if is_named(code) {
                assert_eq!(KeyChord::parse(&chord.name()), Ok(chord));
            }
        }
    }

    #[test]
    fn rejects_unknown_names() {
        for text in [
            "",
            "+",
            "Ctrl+",
            "Ctrl",
            "Hyper+K",
            "Ctrl+Ctrl+K",
            "F0",
            "F25",
            "F05",
            "Num10",
            "KK",
            "é",
            ";",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}

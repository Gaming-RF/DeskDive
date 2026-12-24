//! The compositor's keyboard layout, read from its `xkb_keymap` text. Shortcuts
//! must use the user's real keys: COSMIC drops held modifiers from a character
//! sent on its own, so Ctrl+C would arrive as a typed "c".

use std::collections::HashMap;
use std::sync::LazyLock;

use xkeysym::Keysym;

const SHIFT: u32 = 0xffe1;
const LEVEL3: u32 = 0xfe03;
/// XKB numbers keys eight above the kernel's codes, which libei uses.
const EVDEV_OFFSET: u32 = 8;

/// X11 programs never see keys above this XKB number.
const LAST_KEY: u32 = 255;

/// Layout state that changes without a new keymap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Layout {
    pub group: u32,
    pub caps_lock: bool,
}

#[derive(Debug, Default)]
pub(super) struct Keymap {
    /// In ascending key code order. Groups hold keysyms by shift level.
    keys: Vec<(u32, Vec<Vec<u32>>)>,
}

/// Names as xkbcommon prints them, without the `XK_` prefix.
static NAMES: LazyLock<HashMap<&'static str, u32>> = LazyLock::new(|| {
    (0x20..=0xffff)
        .filter_map(|raw| {
            let name = Keysym::new(raw).name()?;
            Some((name.strip_prefix("XK_").unwrap_or(name), raw))
        })
        .collect()
});

fn keysym(name: &str) -> u32 {
    if let Some(&raw) = NAMES.get(name) {
        return raw;
    }
    let hex = |digits| u32::from_str_radix(digits, 16).ok();
    if let Some(raw) = name.strip_prefix("0x").and_then(hex) {
        return raw;
    }
    name.strip_prefix('U')
        .filter(|digits| digits.len() >= 4)
        .and_then(hex)
        .and_then(char::from_u32)
        .map_or(0, |ch| Keysym::from_char(ch).raw())
}

fn character(symbol: u32) -> Option<char> {
    let symbol = Keysym::new(symbol);
    // Num Lock decides what a keypad key types.
    if symbol.is_keypad_key() {
        return None;
    }
    symbol.key_char().filter(|ch| !ch.is_control())
}

/// Splits at commas that are not inside brackets, braces or parentheses.
fn items(body: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0i32;
    body.split(move |ch| {
        match ch {
            '[' | '{' | '(' => depth += 1,
            ']' | '}' | ')' => depth -= 1,
            _ => {}
        }
        ch == ',' && depth == 0
    })
    .map(str::trim)
}

/// `[ a, A ]`, or `symbols[2]= [ a, A ]` for keys with several properties.
fn group(item: &str) -> Option<Vec<u32>> {
    let list = if item.starts_with('[') {
        item
    } else {
        item.strip_prefix("symbols[")?.split_once('=')?.1.trim()
    };
    let list = list.strip_prefix('[')?.strip_suffix(']')?;
    Some(items(list).map(keysym).collect())
}

impl Keymap {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let (codes, rest) = text
            .split_once("xkb_keycodes")?
            .1
            .split_once("xkb_symbols")?;
        let codes: HashMap<&str, u32> = codes
            .lines()
            .take_while(|line| !line.starts_with("};"))
            .filter_map(|line| {
                let (name, code) = line.trim().strip_suffix(';')?.split_once('=')?;
                let name = name.trim().strip_prefix('<')?.strip_suffix('>')?;
                Some((name, code.trim().parse().ok()?))
            })
            .collect();
        let mut keys = Vec::new();
        for definition in rest.split("key <").skip(1) {
            let (name, definition) = definition.split_once('>')?;
            let body = definition.trim_start().strip_prefix('{')?;
            let body = body.split_once("};")?.0;
            let groups: Vec<_> = items(body).filter_map(group).collect();
            if let Some(code) = codes
                .get(name)
                .filter(|code| **code <= LAST_KEY)
                .and_then(|code| code.checked_sub(EVDEV_OFFSET))
                && !groups.is_empty()
            {
                keys.push((code, groups));
            }
        }
        keys.sort_unstable_by_key(|(code, _)| *code);
        (!keys.is_empty()).then_some(Self { keys })
    }

    /// The key and lowest level in `group` that satisfies `wanted`.
    fn find(&self, group: u32, wanted: impl Fn(u32) -> bool) -> Option<(u32, usize)> {
        // XKB wraps a group that a key does not define.
        let levels =
            |groups: &[Vec<u32>], level| groups[group as usize % groups.len()].get(level).copied();
        (0..4).find_map(|level| {
            self.keys
                .iter()
                .find(|(_, groups)| levels(groups, level).is_some_and(&wanted))
                .map(|(code, _)| (*code, level))
        })
    }

    fn plain(&self, group: u32, symbol: u32) -> Option<u32> {
        self.find(group, |s| s == symbol)
            .and_then(|(code, level)| (level == 0).then_some(code))
    }

    /// Modifiers first, then the key. Reverse them to release.
    fn with_level(&self, group: u32, (code, level): (u32, usize)) -> Option<Vec<u32>> {
        let mut strokes = Vec::with_capacity(3);
        if level & 1 != 0 {
            strokes.push(self.plain(group, SHIFT)?);
        }
        if level & 2 != 0 {
            strokes.push(self.plain(group, LEVEL3)?);
        }
        strokes.push(code);
        Some(strokes)
    }

    /// Strokes that type `ch`, or None if the active layout cannot.
    pub(super) fn typed(&self, ch: char, layout: Layout) -> Option<Vec<u32>> {
        let (code, mut level) = self.find(layout.group, |s| character(s) == Some(ch))?;
        let cased = ch.is_lowercase() || ch.is_uppercase();
        if layout.caps_lock && cased {
            // Layouts disagree on whether Caps Lock reaches AltGr letters.
            if level > 1 {
                return None;
            }
            level ^= 1;
            let other = self
                .keys
                .iter()
                .find(|(c, _)| *c == code)
                .map(|(_, groups)| &groups[layout.group as usize % groups.len()])
                .and_then(|levels| character(*levels.get(level)?))?;
            // Caps Lock only swaps keys that carry both cases of one letter.
            if !other.to_lowercase().eq(ch.to_lowercase()) {
                level ^= 1;
            }
        }
        self.with_level(layout.group, (code, level))
    }

    /// Strokes for one key of a shortcut. With another modifier held, a letter
    /// missing from the active layout (Ctrl+C on a Cyrillic one) uses the key
    /// that carries it in another group, as toolkits expect.
    pub(super) fn shortcut(&self, symbol: u32, layout: Layout, modified: bool) -> Option<Vec<u32>> {
        let matches =
            |s| s == symbol || (character(s).is_some() && character(s) == character(symbol));
        let find = |group| Some((group, self.find(group, matches)?));
        let (group, found) = find(layout.group).or_else(|| {
            modified
                .then(|| (0..4).filter_map(find).find(|(_, (_, level))| *level == 0))
                .flatten()
        })?;
        self.with_level(group, found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from `xkbcli compile-keymap --layout us,ru`, with keys that show
    /// every form xkbcommon prints.
    const US_RU: &str = r#"xkb_keymap {
xkb_keycodes "(unnamed)" {
	minimum = 8;
	<ESC>                = 9;
	<AE02>               = 11;
	<AD01>               = 24;
	<LCTL>               = 37;
	<LFSH>               = 50;
	<AB03>               = 54;
	<KP2>                = 88;
	<LVL3>               = 92;
	<I443>               = 443;
	indicator 1 = "Caps Lock";
	alias <ALGR>         = <RALT>;
};
xkb_types "(unnamed)" {
	type "ONE_LEVEL" { modifiers= none; level_name[1]= "Any"; };
};
xkb_symbols "(unnamed)" {
	name[Group1]="English (US)";
	name[Group2]="Russian";

	key <ESC>                {	[          Escape ] };
	key <AE02>               {
		symbols[1]= [               2,              at ],
		symbols[2]= [               2,        quotedbl ]
	};
	key <AD01>               {
		type[1]= "ALPHABETIC",
		type[2]= "FOUR_LEVEL",
		symbols[1]= [               q,               Q ],
		symbols[2]= [ Cyrillic_shorti, Cyrillic_SHORTI, U20AC, NoSymbol ]
	};
	key <LCTL>               {	[       Control_L ] };
	key <LFSH>               {
		repeat= No,
		symbols[1]= [         Shift_L ],
		actions[1]= [ SetMods(modifiers=Shift,clearLocks) ]
	};
	key <AB03>               {
		symbols[1]= [               c,               C ],
		symbols[2]= [     Cyrillic_es,     Cyrillic_ES ]
	};
	key <KP2>                {	[         KP_Down,            KP_2 ] };
	key <LVL3>               {	[ ISO_Level3_Shift ] };
	key <I443>               {	[        EuroSign ] };
	modifier_map Shift { <LFSH> };
};

};
"#;
    const US: Layout = Layout {
        group: 0,
        caps_lock: false,
    };
    const RU: Layout = Layout {
        group: 1,
        caps_lock: false,
    };

    fn map() -> Keymap {
        Keymap::parse(US_RU).unwrap()
    }

    #[test]
    fn every_layout_types_its_own_characters() {
        let map = map();
        for (ch, layout, strokes) in [
            ('q', US, Some(vec![16])),
            ('Q', US, Some(vec![42, 16])),
            ('@', US, Some(vec![42, 3])),
            ('2', US, Some(vec![3])),
            ('й', US, None),
            // Only on a key that X11 programs cannot receive.
            ('€', US, None),
            ('й', RU, Some(vec![16])),
            ('Й', RU, Some(vec![42, 16])),
            ('"', RU, Some(vec![42, 3])),
            ('€', RU, Some(vec![84, 16])),
            ('@', RU, None),
            ('😀', US, None),
        ] {
            assert_eq!(map.typed(ch, layout), strokes, "{ch} {layout:?}");
        }
    }

    #[test]
    fn caps_lock_swaps_letters_only() {
        let map = map();
        let caps = |layout: Layout| Layout {
            caps_lock: true,
            ..layout
        };
        for (ch, layout, strokes) in [
            ('q', US, Some(vec![42, 16])),
            ('Q', US, Some(vec![16])),
            ('Й', RU, Some(vec![16])),
            ('2', US, Some(vec![3])),
            ('@', US, Some(vec![42, 3])),
        ] {
            assert_eq!(map.typed(ch, caps(layout)), strokes, "{ch} {layout:?}");
        }
    }

    #[test]
    fn shortcuts_keep_the_latin_key_on_other_layouts() {
        let map = map();
        let c = u32::from('c');
        assert_eq!(map.shortcut(c, US, true), Some(vec![46]));
        assert_eq!(map.shortcut(c, RU, true), Some(vec![46]));
        // On its own it would type a different letter, so refuse.
        assert_eq!(map.shortcut(c, RU, false), None);
        assert_eq!(map.shortcut(0xff1b, RU, false), Some(vec![1]));
        assert_eq!(map.shortcut(0xffe3, US, false), Some(vec![29]));
        assert_eq!(map.shortcut(SHIFT, US, false), Some(vec![42]));
    }

    #[test]
    fn unusable_text_is_rejected() {
        for text in ["", "xkb_keymap {", "xkb_keycodes { }; xkb_symbols { };"] {
            assert!(Keymap::parse(text).is_none(), "{text}");
        }
        let truncated = &US_RU[..US_RU.find("<AB03>               {").unwrap() + 40];
        assert!(Keymap::parse(truncated).is_none());
    }

    #[test]
    fn printed_names_resolve() {
        for ch in ' '..='~' {
            let name = Keysym::from_char(ch).name().unwrap();
            assert_eq!(keysym(name.trim_start_matches("XK_")), u32::from(ch));
        }
        assert_eq!(character(keysym("U1F600")), Some('😀'));
        assert_eq!(keysym("0xff0d"), 0xff0d);
        assert_eq!(keysym("NoSymbol"), 0);
        assert_eq!(character(0), None);
    }
}

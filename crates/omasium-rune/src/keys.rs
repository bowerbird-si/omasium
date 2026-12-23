//! Rune key events in the names `omasium-cef` understands.
use omasium::text_input::KeyModifiers;
use rune::{Key, Mods};

/// The helper's key name, and the text the key types.
pub fn name(key: &Key, base: Option<char>) -> Option<(String, Option<String>)> {
    let named = |name: &str| Some((name.to_owned(), None));
    match key {
        Key::Text(text) if text == " " => Some(("space".into(), Some(" ".into()))),
        Key::Text(text) => {
            let key = base.map_or_else(|| text.to_lowercase(), |c| c.to_lowercase().to_string());
            Some((key, Some(text.clone())))
        }
        Key::Command(' ') => named("space"),
        Key::Command(c) => Some((c.to_lowercase().to_string(), None)),
        Key::Enter => named("enter"),
        Key::Backspace => named("backspace"),
        Key::Delete => named("delete"),
        Key::Tab => named("tab"),
        Key::Escape => named("escape"),
        Key::Left => named("left"),
        Key::Right => named("right"),
        Key::Up => named("up"),
        Key::Down => named("down"),
        Key::Home => named("home"),
        Key::End => named("end"),
        Key::PageUp => named("pageup"),
        Key::PageDown => named("pagedown"),
        Key::Insert => named("insert"),
        Key::Function(n) => Some((format!("f{n}"), None)),
        _ => None,
    }
}

pub fn modifiers(mods: Mods, repeat: bool) -> KeyModifiers {
    KeyModifiers {
        shift: mods.shift,
        control: mods.ctrl,
        alt: mods.alt,
        platform: mods.logo,
        altgr: false,
        capslock: false,
        repeat,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_keys_keep_their_base_key_and_text_apart() {
        assert_eq!(
            name(&Key::Text("A".into()), Some('a')),
            Some(("a".into(), Some("A".into())))
        );
        assert_eq!(
            name(&Key::Text("!".into()), Some('1')),
            Some(("1".into(), Some("!".into())))
        );
        assert_eq!(
            name(&Key::Text(" ".into()), None),
            Some(("space".into(), Some(" ".into())))
        );
        assert_eq!(name(&Key::Command('C'), None), Some(("c".into(), None)));
        assert_eq!(name(&Key::Function(5), None), Some(("f5".into(), None)));
        assert_eq!(name(&Key::CapsLock, None), None);
    }
}

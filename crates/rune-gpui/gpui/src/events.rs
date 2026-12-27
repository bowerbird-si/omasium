//! Input events, keystrokes, actions and key bindings.
use std::any::{Any, TypeId};
use std::ops::Deref;
use std::path::PathBuf;
use std::rc::Rc;

use crate::{Bounds, Pixels, Point, SharedString, point, px};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub platform: bool,
    pub function: bool,
}
impl Modifiers {
    pub fn modified(&self) -> bool {
        self.control || self.alt || self.shift || self.platform || self.function
    }
    pub fn none() -> Self {
        Self::default()
    }
    pub fn control() -> Self {
        Self {
            control: true,
            ..Self::default()
        }
    }
    pub fn alt() -> Self {
        Self {
            alt: true,
            ..Self::default()
        }
    }
    pub fn shift() -> Self {
        Self {
            shift: true,
            ..Self::default()
        }
    }
    pub(crate) fn from_rune(m: rune::Mods) -> Self {
        Self {
            control: m.ctrl,
            alt: m.alt,
            shift: m.shift,
            platform: m.logo,
            function: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Keystroke {
    pub modifiers: Modifiers,
    pub key: String,
    /// The text the key types, if any.
    pub key_char: Option<String>,
    /// Shift was held for a symbol, which `modifiers` leave out: `>` says so by itself.
    #[doc(hidden)]
    pub shifted: bool,
    /// Layout-independent Linux XKB/X11 hardware keycode (`evdev + 8`) when reported
    /// by Rune's physical key layer.
    #[doc(hidden)]
    pub physical_key: Option<u32>,
}
impl Keystroke {
    /// Parses `ctrl-shift-t`; the key itself may be `-`.
    pub fn parse(source: &str) -> crate::Result<Self> {
        let mut stroke = Self::default();
        let mut rest = source;
        while let Some((part, tail)) = rest.split_once('-') {
            match part {
                "ctrl" | "secondary" => stroke.modifiers.control = true,
                "alt" => stroke.modifiers.alt = true,
                "shift" => stroke.modifiers.shift = true,
                "cmd" | "super" | "win" => stroke.modifiers.platform = true,
                "fn" => stroke.modifiers.function = true,
                _ => break,
            }
            rest = tail;
        }
        if rest.is_empty() {
            anyhow::bail!("no key in {source:?}");
        }
        stroke.key = rest.to_lowercase();
        Ok(stroke)
    }

    /// GPUI's Linux names: the shift of a shifted symbol is folded into the symbol.
    pub(crate) fn from_rune(key: &rune::Key, mods: rune::Mods, base: Option<char>) -> Option<Self> {
        use rune::Key as K;
        let mut modifiers = Modifiers::from_rune(mods);
        let shifted = modifiers.shift;
        let named = |name: &str| Some((name.to_owned(), None::<String>));
        let (key, key_char) = match key {
            K::Text(t) if t == " " => ("space".into(), Some(" ".into())),
            K::Text(t) => {
                let cased = t.to_lowercase() != t.to_uppercase();
                let key = if cased {
                    // A layout without Latin letters still answers to its Latin shortcuts.
                    match base.filter(char::is_ascii) {
                        Some(c) if !t.is_ascii() => c.to_ascii_lowercase().to_string(),
                        _ => t.to_lowercase(),
                    }
                } else {
                    modifiers.shift = false;
                    t.clone()
                };
                (key, Some(t.clone()))
            }
            K::Command(' ') => ("space".into(), None),
            K::Command(c) => {
                modifiers.shift &= c.is_alphanumeric();
                (c.to_lowercase().to_string(), None)
            }
            K::Enter => named("enter")?,
            K::Backspace => named("backspace")?,
            K::Delete => named("delete")?,
            K::Tab => named("tab")?,
            K::Escape => named("escape")?,
            K::Left => named("left")?,
            K::Right => named("right")?,
            K::Up => named("up")?,
            K::Down => named("down")?,
            K::Home => named("home")?,
            K::End => named("end")?,
            K::PageUp => named("pageup")?,
            K::PageDown => named("pagedown")?,
            K::Insert => named("insert")?,
            K::BrowserBack => named("back")?,
            K::BrowserForward => named("forward")?,
            K::ContextMenu => named("menu")?,
            K::Function(n) => (format!("f{n}"), None),
            K::Modifier { modifier, .. } => {
                let name = match modifier {
                    rune::Modifier::ShiftLeft | rune::Modifier::ShiftRight => "shift",
                    rune::Modifier::ControlLeft | rune::Modifier::ControlRight => "control",
                    rune::Modifier::AltLeft | rune::Modifier::AltRight => "alt",
                    rune::Modifier::AltGraph => "altgraph",
                    rune::Modifier::SuperLeft
                    | rune::Modifier::SuperRight
                    | rune::Modifier::MetaLeft
                    | rune::Modifier::MetaRight => "meta",
                    _ => return None,
                };
                return Some(Self {
                    shifted: false,
                    modifiers,
                    key: name.to_owned(),
                    key_char: None,
                    physical_key: modifier_to_xkb_keycode(*modifier),
                });
            }
            _ => return None,
        };
        Some(Self {
            shifted: shifted && !modifiers.shift,
            modifiers,
            key,
            key_char: key_char
                .filter(|_| !modifiers.control && !modifiers.alt && !modifiers.platform),
            physical_key: None,
        })
    }

    pub(crate) fn with_physical(mut self, code: Option<rune::PhysicalKeyCode>) -> Self {
        if let Some(xkb) = code.and_then(physical_key_to_xkb_keycode) {
            self.physical_key = Some(xkb);
        }
        self
    }

    pub(crate) fn matches(&self, binding: &Self) -> bool {
        // The binding of a shifted symbol may name shift or leave it out.
        let symbol = !binding.key.contains(char::is_alphanumeric);
        let shift = self.modifiers.shift == binding.modifiers.shift
            || symbol && (self.shifted || self.modifiers.shift);
        let same = Modifiers {
            shift: binding.modifiers.shift,
            ..self.modifiers
        } == binding.modifiers;
        if self.key == binding.key && same && shift {
            return true;
        }
        // `ctrl-shift-=` reaches GPUI apps both as typed and as the `+` it draws.
        binding.modifiers.shift
            && self.modifiers
                == Modifiers {
                    shift: false,
                    ..binding.modifiers
                }
            && self.key_char.as_deref() == Some(binding.key.as_str())
    }
}

fn modifier_to_xkb_keycode(modifier: rune::Modifier) -> Option<u32> {
    let evdev: u32 = match modifier {
        rune::Modifier::ShiftLeft => 42,
        rune::Modifier::ShiftRight => 54,
        rune::Modifier::ControlLeft => 29,
        rune::Modifier::ControlRight => 97,
        rune::Modifier::AltLeft => 56,
        rune::Modifier::AltRight | rune::Modifier::AltGraph => 100,
        rune::Modifier::SuperLeft | rune::Modifier::MetaLeft => 125,
        rune::Modifier::SuperRight | rune::Modifier::MetaRight => 126,
        _ => return None,
    };
    Some(evdev + 8)
}

/// Convert Rune's layout-independent [`rune::PhysicalKeyCode`] to its Linux XKB/X11
/// hardware keycode (`evdev + 8`) so Chromium populates `KeyboardEvent.code`.
pub(crate) fn physical_key_to_xkb_keycode(code: rune::PhysicalKeyCode) -> Option<u32> {
    use rune::PhysicalKeyCode as P;
    let evdev: u32 = match code {
        P::Escape => 1,
        P::Digit1 => 2,
        P::Digit2 => 3,
        P::Digit3 => 4,
        P::Digit4 => 5,
        P::Digit5 => 6,
        P::Digit6 => 7,
        P::Digit7 => 8,
        P::Digit8 => 9,
        P::Digit9 => 10,
        P::Digit0 => 11,
        P::Minus => 12,
        P::Equal => 13,
        P::Backspace => 14,
        P::Tab => 15,
        P::KeyQ => 16,
        P::KeyW => 17,
        P::KeyE => 18,
        P::KeyR => 19,
        P::KeyT => 20,
        P::KeyY => 21,
        P::KeyU => 22,
        P::KeyI => 23,
        P::KeyO => 24,
        P::KeyP => 25,
        P::BracketLeft => 26,
        P::BracketRight => 27,
        P::Enter => 28,
        P::ControlLeft => 29,
        P::KeyA => 30,
        P::KeyS => 31,
        P::KeyD => 32,
        P::KeyF => 33,
        P::KeyG => 34,
        P::KeyH => 35,
        P::KeyJ => 36,
        P::KeyK => 37,
        P::KeyL => 38,
        P::Semicolon => 39,
        P::Quote => 40,
        P::Backquote => 41,
        P::ShiftLeft => 42,
        P::Backslash => 43,
        P::KeyZ => 44,
        P::KeyX => 45,
        P::KeyC => 46,
        P::KeyV => 47,
        P::KeyB => 48,
        P::KeyN => 49,
        P::KeyM => 50,
        P::Comma => 51,
        P::Period => 52,
        P::Slash => 53,
        P::ShiftRight => 54,
        P::NumpadMultiply => 55,
        P::AltLeft => 56,
        P::Space => 57,
        P::CapsLock => 58,
        P::F1 => 59,
        P::F2 => 60,
        P::F3 => 61,
        P::F4 => 62,
        P::F5 => 63,
        P::F6 => 64,
        P::F7 => 65,
        P::F8 => 66,
        P::F9 => 67,
        P::F10 => 68,
        P::NumLock => 69,
        P::ScrollLock => 70,
        P::Numpad7 => 71,
        P::Numpad8 => 72,
        P::Numpad9 => 73,
        P::NumpadSubtract => 74,
        P::Numpad4 => 75,
        P::Numpad5 => 76,
        P::Numpad6 => 77,
        P::NumpadAdd => 78,
        P::Numpad1 => 79,
        P::Numpad2 => 80,
        P::Numpad3 => 81,
        P::Numpad0 => 82,
        P::NumpadDecimal => 83,
        P::Lang5 => 85,
        P::IntlBackslash => 86,
        P::F11 => 87,
        P::F12 => 88,
        P::IntlRo => 89,
        P::Lang3 => 90,
        P::Lang4 => 91,
        P::Convert => 92,
        P::KanaMode => 93,
        P::NonConvert => 94,
        P::NumpadEnter => 96,
        P::ControlRight => 97,
        P::NumpadDivide => 98,
        P::PrintScreen => 99,
        P::AltRight => 100,
        P::Home => 102,
        P::ArrowUp => 103,
        P::PageUp => 104,
        P::ArrowLeft => 105,
        P::ArrowRight => 106,
        P::End => 107,
        P::ArrowDown => 108,
        P::PageDown => 109,
        P::Insert => 110,
        P::Delete => 111,
        P::AudioVolumeMute => 113,
        P::AudioVolumeDown => 114,
        P::AudioVolumeUp => 115,
        P::NumpadEqual => 117,
        P::Pause => 119,
        P::NumpadComma => 121,
        P::Lang1 => 122,
        P::Lang2 => 123,
        P::IntlYen => 124,
        P::SuperLeft => 125,
        P::SuperRight => 126,
        P::ContextMenu => 127,
        P::MediaTrackNext => 163,
        P::MediaPlayPause => 164,
        P::MediaTrackPrevious => 165,
        P::MediaStop => 166,
        P::F13 => 183,
        P::F14 => 184,
        P::F15 => 185,
        P::F16 => 186,
        P::F17 => 187,
        P::F18 => 188,
        P::F19 => 189,
        P::F20 => 190,
        P::F21 => 191,
        P::F22 => 192,
        P::F23 => 193,
        P::F24 => 194,
        _ => return None,
    };
    Some(evdev + 8)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyDownEvent {
    pub keystroke: Keystroke,
    pub is_held: bool,
    pub prefer_character_input: bool,
}
#[derive(Clone, Debug)]
pub struct KeyUpEvent {
    pub keystroke: Keystroke,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capslock {
    pub on: bool,
}
#[derive(Clone, Debug, Default)]
pub struct ModifiersChangedEvent {
    pub modifiers: Modifiers,
    pub capslock: Capslock,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NavigationDirection {
    #[default]
    Back,
    Forward,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
    Navigate(NavigationDirection),
}
impl MouseButton {
    pub(crate) fn from_rune(button: rune::PointerButton) -> Option<Self> {
        use rune::PointerButton as B;
        Some(match button {
            B::Primary => Self::Left,
            B::Secondary => Self::Right,
            B::Middle => Self::Middle,
            B::Back => Self::Navigate(NavigationDirection::Back),
            B::Forward => Self::Navigate(NavigationDirection::Forward),
            _ => return None,
        })
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TouchPhase {
    Started,
    #[default]
    Moved,
    Ended,
    Cancelled,
}
#[derive(Clone, Debug, Default)]
pub struct MouseDownEvent {
    pub button: MouseButton,
    pub position: Point<Pixels>,
    pub modifiers: Modifiers,
    pub click_count: usize,
    pub first_mouse: bool,
}
#[derive(Clone, Debug, Default)]
pub struct MouseUpEvent {
    pub button: MouseButton,
    pub position: Point<Pixels>,
    pub modifiers: Modifiers,
    pub click_count: usize,
}
#[derive(Clone, Debug, Default)]
pub struct MouseMoveEvent {
    pub position: Point<Pixels>,
    pub pressed_button: Option<MouseButton>,
    pub modifiers: Modifiers,
}
impl MouseMoveEvent {
    pub fn dragging(&self) -> bool {
        self.pressed_button == Some(MouseButton::Left)
    }
}
#[derive(Clone, Debug, Default)]
pub struct MouseExitEvent {
    pub position: Point<Pixels>,
    pub pressed_button: Option<MouseButton>,
    pub modifiers: Modifiers,
}
#[derive(Clone, Copy, Debug)]
pub enum ScrollDelta {
    Pixels(Point<Pixels>),
    Lines(Point<f32>),
}
impl Default for ScrollDelta {
    fn default() -> Self {
        Self::Lines(Point::default())
    }
}
impl ScrollDelta {
    pub fn precise(&self) -> bool {
        matches!(self, Self::Pixels(_))
    }
    pub fn pixel_delta(&self, line_height: Pixels) -> Point<Pixels> {
        match *self {
            Self::Pixels(delta) => delta,
            Self::Lines(delta) => point(px(line_height.0 * delta.x), px(line_height.0 * delta.y)),
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollSource {
    #[default]
    Pointer,
    Touch,
}
#[derive(Clone, Debug, Default)]
pub struct ScrollEvent {
    pub position: Point<Pixels>,
    pub delta: ScrollDelta,
    pub modifiers: Modifiers,
    pub touch_phase: TouchPhase,
    pub source: ScrollSource,
}
#[derive(Clone, Debug, Default)]
pub struct PinchEvent {
    pub position: Point<Pixels>,
    pub delta: f32,
    pub modifiers: Modifiers,
    pub phase: TouchPhase,
}
macro_rules! modified {
    ($($name:ident)*) => {$(
        impl Deref for $name {
            type Target = Modifiers;
            fn deref(&self) -> &Modifiers { &self.modifiers }
        }
    )*};
}
modified!(ModifiersChangedEvent MouseExitEvent ScrollEvent PinchEvent);

#[derive(Clone, Debug, Default)]
pub struct MouseClickEvent {
    pub down: MouseDownEvent,
    pub up: MouseUpEvent,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyboardButton {
    #[default]
    Enter,
    Space,
}
#[derive(Clone, Debug, Default)]
pub struct KeyboardClickEvent {
    pub button: KeyboardButton,
    pub bounds: Bounds<Pixels>,
}
#[derive(Clone, Debug)]
pub enum ClickEvent {
    Mouse(MouseClickEvent),
    Keyboard(KeyboardClickEvent),
}
impl Default for ClickEvent {
    fn default() -> Self {
        Self::Keyboard(KeyboardClickEvent::default())
    }
}
impl ClickEvent {
    pub fn modifiers(&self) -> Modifiers {
        match self {
            Self::Mouse(e) => e.up.modifiers,
            Self::Keyboard(_) => Modifiers::default(),
        }
    }
    pub fn position(&self) -> Point<Pixels> {
        match self {
            Self::Mouse(e) => e.up.position,
            Self::Keyboard(e) => point(e.bounds.left(), e.bounds.bottom()),
        }
    }
    pub fn click_count(&self) -> usize {
        match self {
            Self::Mouse(e) => e.up.click_count,
            Self::Keyboard(_) => 1,
        }
    }
    pub fn is_keyboard(&self) -> bool {
        matches!(self, Self::Keyboard(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchPhase {
    Capture,
    Bubble,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalDragPayload {
    Files(FileDragPaths),
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileDragPaths(Vec<(PathBuf, bool)>);
impl FileDragPaths {
    /// Paths, each with whether it is a directory.
    pub fn new(entries: impl IntoIterator<Item = (PathBuf, bool)>) -> Self {
        Self(entries.into_iter().collect())
    }
    pub fn entries(&self) -> &[(PathBuf, bool)] {
        &self.0
    }
}

/// A command keys or listeners can be bound to.
pub trait Action: Any + std::fmt::Debug {
    fn boxed_clone(&self) -> Box<dyn Action>;
    fn name(&self) -> &'static str;
    fn as_any(&self) -> &dyn Any;
}

/// Declares unit-struct actions: `actions!(namespace, [Copy, Paste])`.
#[macro_export]
macro_rules! actions {
    ($namespace:path, [ $( $(#[$attr:meta])* $name:ident ),* $(,)? ]) => {$(
        $(#[$attr])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct $name;
        impl $crate::Action for $name {
            fn boxed_clone(&self) -> ::std::boxed::Box<dyn $crate::Action> { ::std::boxed::Box::new(*self) }
            fn name(&self) -> &'static str { concat!(stringify!($namespace), "::", stringify!($name)) }
            fn as_any(&self) -> &dyn ::std::any::Any { self }
        }
    )*};
}

pub struct KeyBinding {
    pub(crate) keystroke: Keystroke,
    pub(crate) action: Box<dyn Action>,
    pub(crate) context: Option<SharedString>,
}
impl KeyBinding {
    /// `context` names a key context on the focused element or one around it. Sequences and
    /// context expressions are not supported; the shell uses neither.
    pub fn new<A: Action>(keystroke: &str, action: A, context: Option<&'static str>) -> Self {
        Self {
            keystroke: Keystroke::parse(keystroke).expect("valid key binding"),
            action: Box::new(action),
            context: context.map(SharedString::new_static),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyContext(pub(crate) SharedString);
impl From<&'static str> for KeyContext {
    fn from(name: &'static str) -> Self {
        Self(name.into())
    }
}
impl KeyContext {
    pub fn contains(&self, name: &str) -> bool {
        self.0.split_whitespace().any(|part| part == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputPreference {
    CharacterInput,
    KeyBindings,
}
#[derive(Debug)]
pub struct KeystrokeEvent {
    pub keystroke: Keystroke,
    pub input_preference: InputPreference,
    pub action: Option<Box<dyn Action>>,
    pub context_stack: Vec<KeyContext>,
}

pub(crate) type ActionListener = (
    TypeId,
    Rc<dyn Fn(&dyn Any, &mut crate::Window, &mut crate::App)>,
);

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Key, Mods};

    fn stroke(key: Key, mods: Mods, base: Option<char>) -> (String, bool, Option<String>) {
        let k = Keystroke::from_rune(&key, mods, base).unwrap();
        (k.key, k.modifiers.shift, k.key_char)
    }

    #[test]
    fn keys_carry_gpui_linux_names() {
        let shift = Mods {
            shift: true,
            ..Mods::default()
        };
        assert_eq!(
            stroke(Key::Text("A".into()), shift, Some('a')),
            ("a".into(), true, Some("A".into()))
        );
        assert_eq!(
            stroke(Key::Text("!".into()), shift, Some('1')),
            ("!".into(), false, Some("!".into()))
        );
        assert_eq!(
            stroke(Key::Text("ж".into()), Mods::default(), Some(';')),
            (";".into(), false, Some("ж".into()))
        );
        assert_eq!(
            stroke(Key::Text(" ".into()), Mods::default(), None),
            ("space".into(), false, Some(" ".into()))
        );
        assert_eq!(
            stroke(Key::Function(5), Mods::default(), None),
            ("f5".into(), false, None)
        );
        assert_eq!(
            Keystroke::from_rune(&Key::CapsLock, Mods::default(), None),
            None
        );
    }

    #[test]
    fn bindings_parse_modifiers_and_a_dash_key() {
        let k = Keystroke::parse("ctrl-shift-t").unwrap();
        assert!(k.modifiers.control && k.modifiers.shift && k.key == "t");
        assert_eq!(Keystroke::parse("ctrl--").unwrap().key, "-");
        assert_eq!(Keystroke::parse("copy").unwrap().key, "copy");
        assert!(Keystroke::parse("ctrl-").is_err());
    }

    #[test]
    fn a_symbol_answers_to_shift_only_when_it_was_held() {
        let typed = |symbol, shift| {
            let mods = Mods {
                ctrl: true,
                cmd: true,
                shift,
                ..Mods::default()
            };
            Keystroke::from_rune(&Key::Command(symbol), mods, None).unwrap()
        };
        let hits =
            |typed: Keystroke, binding: &str| typed.matches(&Keystroke::parse(binding).unwrap());
        for (plain, shifted) in [('.', '>'), ('\\', '|'), ('/', '?')] {
            // A page's own shortcut.
            assert!(!hits(typed(plain, false), &format!("ctrl-shift-{plain}")));
            assert!(hits(typed(shifted, true), &format!("ctrl-shift-{shifted}")));
            assert!(hits(typed(shifted, true), &format!("ctrl-{shifted}")));
        }
        // On a layout where the dot itself takes shift.
        assert!(hits(typed('.', true), "ctrl-shift-."));
        assert!(hits(typed('=', false), "ctrl-="));
        assert!(!hits(typed('T', false), "ctrl-shift-t") && hits(typed('T', true), "ctrl-shift-t"));
    }

    #[test]
    fn physical_keys_and_standalone_modifiers_carry_xkb_keycodes() {
        let a = Keystroke::from_rune(&Key::Text("a".into()), Mods::default(), Some('a'))
            .unwrap()
            .with_physical(Some(rune::PhysicalKeyCode::KeyA));
        assert_eq!(a.physical_key, Some(38));

        let slash = Keystroke::from_rune(&Key::Text("/".into()), Mods::default(), Some('/'))
            .unwrap()
            .with_physical(Some(rune::PhysicalKeyCode::Slash));
        assert_eq!(slash.physical_key, Some(61));

        let ctrl_l = Keystroke::from_rune(
            &Key::Modifier {
                modifier: rune::Modifier::ControlLeft,
                pressed: true,
            },
            Mods {
                ctrl: true,
                ..Mods::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(ctrl_l.key, "control");
        assert_eq!(ctrl_l.key_char, None);
        assert_eq!(ctrl_l.physical_key, Some(37));

        let shift_r = Keystroke::from_rune(
            &Key::Modifier {
                modifier: rune::Modifier::ShiftRight,
                pressed: false,
            },
            Mods::default(),
            None,
        )
        .unwrap();
        assert_eq!(shift_r.key, "shift");
        assert_eq!(shift_r.physical_key, Some(62));
    }
}

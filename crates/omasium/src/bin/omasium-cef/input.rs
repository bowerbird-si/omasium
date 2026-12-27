//! CEF-side keyboard, IME composition, selection, clipboard and text drag bridge.
//!
//! All callbacks and dispatch functions run on CEF's UI thread and never log
//! composed, selected or clipboard text.
use std::sync::Mutex;

use cef::*;
use omasium::text_input::{
    CEF_INVALID_RANGE, CompositionRangeSnapshot, EditCommand, ImeCommand, ImeUnderline, KeyInput,
    SelectionSnapshot, TextDrag, TextInputModeState, UnderlineStyle, Utf16Range, ViewRect,
    text_fits_message, utf16_len,
};
use omasium::{Input, Update};

const INVALID_CEF_RANGE: Range = Range {
    from: CEF_INVALID_RANGE.0,
    to: CEF_INVALID_RANGE.1,
};

/// Per-document input state tracked on CEF's UI thread.
#[derive(Default)]
pub struct ImeTracker {
    text_input_mode: TextInputModeState,
    selected_range: Option<Utf16Range>,
    selected_text: Option<String>,
    password_masked: bool,
    composing: bool,
}

impl ImeTracker {
    pub fn reset_for_document(&mut self) {
        self.text_input_mode = TextInputModeState::Default;
        self.selected_range = None;
        self.selected_text = None;
        self.password_masked = false;
        self.composing = false;
    }

    pub fn is_editable(&self) -> bool {
        self.text_input_mode.is_editable()
    }

    fn copyable_selected_text(&self) -> Option<String> {
        if self.password_masked {
            return None;
        }
        self.selected_text
            .as_ref()
            .filter(|s| !s.is_empty())
            .cloned()
    }
}

pub fn to_cef_range(range: Option<Utf16Range>) -> Range {
    match range {
        Some(r) => {
            let (from, to) = r.to_cef_bounds();
            Range { from, to }
        }
        None => INVALID_CEF_RANGE,
    }
}

fn to_cef_underline(underline: &ImeUnderline) -> CompositionUnderline {
    let style = match underline.style {
        UnderlineStyle::Solid => CompositionUnderlineStyle::SOLID,
        UnderlineStyle::Dot => CompositionUnderlineStyle::DOT,
        UnderlineStyle::Dash => CompositionUnderlineStyle::DASH,
        UnderlineStyle::None => CompositionUnderlineStyle::NONE,
    };
    CompositionUnderline {
        range: to_cef_range(Some(underline.range)),
        color: 0xFF00_0000,
        background_color: 0,
        thick: i32::from(underline.thick),
        style,
        ..Default::default()
    }
}

pub fn map_text_input_mode(mode: TextInputMode) -> TextInputModeState {
    match mode {
        TextInputMode::NONE => TextInputModeState::None,
        TextInputMode::TEXT => TextInputModeState::Text,
        TextInputMode::TEL => TextInputModeState::Tel,
        TextInputMode::URL => TextInputModeState::Url,
        TextInputMode::EMAIL => TextInputModeState::Email,
        TextInputMode::NUMERIC => TextInputModeState::Numeric,
        TextInputMode::DECIMAL => TextInputModeState::Decimal,
        TextInputMode::SEARCH => TextInputModeState::Search,
        _ => TextInputModeState::Default,
    }
}

pub fn handle_ime_composition_range_changed(
    selected_range: Option<&Range>,
    character_bounds: Option<&[Rect]>,
    emit: impl FnOnce(Update),
) {
    let range = selected_range
        .and_then(|r| Utf16Range::from_cef_bounds(r.from, r.to))
        .unwrap_or_default();
    // Oversized geometry is optional. Fall back to the last known caret
    // instead of truncating a range or overflowing the event frame.
    let bounds = character_bounds
        .filter(|bounds| bounds.len() <= 2048)
        .unwrap_or(&[])
        .iter()
        .map(|r| ViewRect {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        })
        .collect();
    emit(Update::CompositionRange(CompositionRangeSnapshot {
        range,
        character_bounds: bounds,
    }));
}

pub fn handle_text_selection_changed(
    selected_text: Option<&CefString>,
    selected_range: Option<&Range>,
    tracker: &Mutex<ImeTracker>,
    emit: impl FnOnce(Update),
) {
    let range = selected_range.and_then(|r| Utf16Range::from_cef_bounds(r.from, r.to));
    let raw_text = selected_text.map(ToString::to_string);
    // CEF passes NULL selected_text for password fields even when selected_range is non-empty.
    let password_masked = range.is_some_and(|r| !r.is_empty()) && raw_text.is_none();
    let text = if password_masked {
        None
    } else {
        raw_text.filter(|s| !s.is_empty() && text_fits_message(s))
    };
    {
        let mut state = tracker.lock().unwrap();
        state.selected_range = range;
        state.selected_text = text.clone();
        state.password_masked = password_masked;
    }
    emit(Update::Selection(SelectionSnapshot {
        range,
        selected_text: text,
        password_masked,
    }));
}

pub fn handle_virtual_keyboard_requested(
    input_mode: TextInputMode,
    tracker: &Mutex<ImeTracker>,
    emit: impl FnOnce(Update),
) {
    let mode = map_text_input_mode(input_mode);
    {
        let mut state = tracker.lock().unwrap();
        state.text_input_mode = mode;
        if mode == TextInputModeState::None {
            state.composing = false;
        }
    }
    emit(Update::TextInputState(mode));
}

pub fn dispatch_input(
    browser: &Browser,
    host: &BrowserHost,
    input: &Input,
    tracker: &Mutex<ImeTracker>,
    emit: impl Fn(Update),
) {
    match input {
        Input::Pointer {
            x,
            y,
            modifiers,
            action,
        } => super::pointer::dispatch_pointer(host, *x, *y, *modifiers, action),
        Input::Key(key) => dispatch_key(host, key, tracker),
        Input::Ime(ime) => dispatch_ime(host, ime, tracker),
        Input::Edit(edit) => dispatch_edit(browser, host, edit, tracker, emit),
        Input::Drag(drag) => dispatch_drag(host, drag),
    }
}

fn dispatch_key(host: &BrowserHost, key: &KeyInput, tracker: &Mutex<ImeTracker>) {
    let editable = tracker.lock().unwrap().is_editable();
    let mut modifiers = key.modifiers;
    if key.repeat {
        modifiers |= sys::cef_event_flags_t::EVENTFLAG_IS_REPEAT.0;
    }
    let native_key_code = if key.native_key_code > 0 {
        key.native_key_code
    } else {
        fallback_native_key_code(&key.key)
    };
    let windows_key_code =
        virtual_key_for_native_code(native_key_code).unwrap_or_else(|| virtual_key(&key.key));
    let (character, unmodified_character) = key_event_characters(key, modifiers);

    let mut event = KeyEvent {
        type_: if key.down {
            KeyEventType::RAWKEYDOWN
        } else {
            KeyEventType::KEYUP
        },
        windows_key_code,
        native_key_code,
        modifiers,
        character,
        unmodified_character,
        focus_on_editable_field: i32::from(editable),
        ..Default::default()
    };
    host.send_key_event(Some(&event));

    let ctrl_or_alt = sys::cef_event_flags_t::EVENTFLAG_CONTROL_DOWN.0
        | sys::cef_event_flags_t::EVENTFLAG_ALT_DOWN.0;
    let altgr = sys::cef_event_flags_t::EVENTFLAG_ALTGR_DOWN.0;
    let allow_char = key.down
        && key.emit_char
        && !key.text.is_empty()
        && ((modifiers & ctrl_or_alt) == 0 || (modifiers & altgr) != 0);

    if allow_char {
        for unit in key.text.encode_utf16() {
            event.type_ = KeyEventType::CHAR;
            event.windows_key_code = unit.into();
            event.character = unit;
            event.unmodified_character = unit;
            host.send_key_event(Some(&event));
        }
    }
}

fn key_event_characters(key: &KeyInput, modifiers: u32) -> (u16, u16) {
    let shift_down = (modifiers & sys::cef_event_flags_t::EVENTFLAG_SHIFT_DOWN.0) != 0;
    if !key.text.is_empty() {
        let mut units = key.text.encode_utf16();
        if let (Some(u), None) = (units.next(), units.next()) {
            let unmod = unmodified_char_for_key(&key.key).unwrap_or(u);
            return (u, unmod);
        }
    }
    if key.key == "space" {
        return (b' ' as u16, b' ' as u16);
    }
    if key.key == "enter" {
        return (b'\r' as u16, b'\r' as u16);
    }
    let mut chars = key.key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let ch = if shift_down && c.is_ascii_lowercase() {
            c.to_ascii_uppercase()
        } else {
            c
        };
        let mut buf = [0u16; 2];
        if ch.encode_utf16(&mut buf).len() == 1 {
            let unmod = unmodified_char_for_key(&key.key).unwrap_or(buf[0]);
            return (buf[0], unmod);
        }
    }
    (0, 0)
}

fn unmodified_char_for_key(key: &str) -> Option<u16> {
    let ch = match key {
        "space" => ' ',
        "enter" => '\r',
        "!" => '1',
        "@" => '2',
        "#" => '3',
        "$" => '4',
        "%" => '5',
        "^" => '6',
        "&" => '7',
        "*" => '8',
        "(" => '9',
        ")" => '0',
        "_" => '-',
        "+" => '=',
        "{" => '[',
        "}" => ']',
        "|" => '\\',
        ":" => ';',
        "\"" => '\'',
        "~" => '`',
        "<" => ',',
        ">" => '.',
        "?" => '/',
        other => {
            let mut it = other.chars();
            let c = it.next()?;
            if it.next().is_some() {
                return None;
            }
            c.to_ascii_lowercase()
        }
    };
    let mut buf = [0u16; 2];
    (ch.encode_utf16(&mut buf).len() == 1).then_some(buf[0])
}

/// Fallback Linux XKB/X11 hardware keycode (`evdev + 8`) when a key event carries no
/// explicit `native_key_code`, ensuring Chromium always populates `KeyboardEvent.code`.
pub fn fallback_native_key_code(key: &str) -> i32 {
    let evdev: i32 = match key {
        "escape" => 1,
        "1" | "!" => 2,
        "2" | "@" => 3,
        "3" | "#" => 4,
        "4" | "$" => 5,
        "5" | "%" => 6,
        "6" | "^" => 7,
        "7" | "&" => 8,
        "8" | "*" => 9,
        "9" | "(" => 10,
        "0" | ")" => 11,
        "-" | "_" => 12,
        "=" | "+" => 13,
        "backspace" => 14,
        "tab" => 15,
        "q" | "Q" => 16,
        "w" | "W" => 17,
        "e" | "E" => 18,
        "r" | "R" => 19,
        "t" | "T" => 20,
        "y" | "Y" => 21,
        "u" | "U" => 22,
        "i" | "I" => 23,
        "o" | "O" => 24,
        "p" | "P" => 25,
        "[" | "{" => 26,
        "]" | "}" => 27,
        "enter" => 28,
        "control" => 29,
        "a" | "A" => 30,
        "s" | "S" => 31,
        "d" | "D" => 32,
        "f" | "F" => 33,
        "g" | "G" => 34,
        "h" | "H" => 35,
        "j" | "J" => 36,
        "k" | "K" => 37,
        "l" | "L" => 38,
        ";" | ":" => 39,
        "'" | "\"" => 40,
        "`" | "~" => 41,
        "shift" => 42,
        "\\" | "|" => 43,
        "z" | "Z" => 44,
        "x" | "X" => 45,
        "c" | "C" => 46,
        "v" | "V" => 47,
        "b" | "B" => 48,
        "n" | "N" => 49,
        "m" | "M" => 50,
        "," | "<" => 51,
        "." | ">" => 52,
        "/" | "?" => 53,
        "alt" => 56,
        "space" => 57,
        "capslock" => 58,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "numlock" => 69,
        "scrolllock" => 70,
        "f11" => 87,
        "f12" => 88,
        "printscreen" => 99,
        "altgraph" => 100,
        "home" => 102,
        "up" => 103,
        "pageup" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" => 109,
        "insert" => 110,
        "delete" => 111,
        "pause" => 119,
        "meta" => 125,
        "menu" => 127,
        _ => return 0,
    };
    evdev + 8
}

/// Map a Linux XKB/X11 hardware keycode (`evdev + 8`) to its Windows virtual-key code
/// (including OEM punctuation and standalone modifier VKs without aliasing navigation keys).
pub fn virtual_key_for_native_code(native_key_code: i32) -> Option<i32> {
    if native_key_code <= 8 {
        return None;
    }
    let vk = match native_key_code - 8 {
        1 => 27,   // Escape
        2 => 49,   // Digit1
        3 => 50,   // Digit2
        4 => 51,   // Digit3
        5 => 52,   // Digit4
        6 => 53,   // Digit5
        7 => 54,   // Digit6
        8 => 55,   // Digit7
        9 => 56,   // Digit8
        10 => 57,  // Digit9
        11 => 48,  // Digit0
        12 => 189, // VK_OEM_MINUS
        13 => 187, // VK_OEM_PLUS ('=')
        14 => 8,   // Backspace
        15 => 9,   // Tab
        16 => b'Q' as i32,
        17 => b'W' as i32,
        18 => b'E' as i32,
        19 => b'R' as i32,
        20 => b'T' as i32,
        21 => b'Y' as i32,
        22 => b'U' as i32,
        23 => b'I' as i32,
        24 => b'O' as i32,
        25 => b'P' as i32,
        26 => 219,     // VK_OEM_4 ('[')
        27 => 221,     // VK_OEM_6 (']')
        28 | 96 => 13, // Enter / NumpadEnter
        29 | 97 => 17, // VK_CONTROL
        30 => b'A' as i32,
        31 => b'S' as i32,
        32 => b'D' as i32,
        33 => b'F' as i32,
        34 => b'G' as i32,
        35 => b'H' as i32,
        36 => b'J' as i32,
        37 => b'K' as i32,
        38 => b'L' as i32,
        39 => 186,     // VK_OEM_1 (';')
        40 => 222,     // VK_OEM_7 ('\'')
        41 => 192,     // VK_OEM_3 ('`')
        42 | 54 => 16, // VK_SHIFT
        43 => 220,     // VK_OEM_5 ('\\')
        44 => b'Z' as i32,
        45 => b'X' as i32,
        46 => b'C' as i32,
        47 => b'V' as i32,
        48 => b'B' as i32,
        49 => b'N' as i32,
        50 => b'M' as i32,
        51 => 188,                                      // VK_OEM_COMMA
        52 => 190,                                      // VK_OEM_PERIOD
        53 => 191,                                      // VK_OEM_2 ('/')
        55 => 106,                                      // VK_MULTIPLY
        56 | 100 => 18,                                 // VK_MENU (Alt)
        57 => 32,                                       // Space
        58 => 20,                                       // VK_CAPITAL (CapsLock)
        59..=68 => 112 + (native_key_code - 8 - 59),    // F1..F10
        69 => 144,                                      // VK_NUMLOCK
        70 => 145,                                      // VK_SCROLL
        71 => 103,                                      // Numpad7
        72 => 104,                                      // Numpad8
        73 => 105,                                      // Numpad9
        74 => 109,                                      // VK_SUBTRACT
        75 => 100,                                      // Numpad4
        76 => 101,                                      // Numpad5
        77 => 102,                                      // Numpad6
        78 => 107,                                      // VK_ADD
        79 => 97,                                       // Numpad1
        80 => 98,                                       // Numpad2
        81 => 99,                                       // Numpad3
        82 => 96,                                       // Numpad0
        83 => 110,                                      // VK_DECIMAL
        86 => 226,                                      // VK_OEM_102 (IntlBackslash)
        87 => 122,                                      // F11
        88 => 123,                                      // F12
        98 => 111,                                      // VK_DIVIDE
        99 => 44,                                       // VK_SNAPSHOT (PrintScreen)
        102 => 36,                                      // Home
        103 => 38,                                      // ArrowUp
        104 => 33,                                      // PageUp
        105 => 37,                                      // ArrowLeft
        106 => 39,                                      // ArrowRight
        107 => 35,                                      // End
        108 => 40,                                      // ArrowDown
        109 => 34,                                      // PageDown
        110 => 45,                                      // Insert
        111 => 46,                                      // Delete
        119 => 19,                                      // VK_PAUSE
        125 => 91,                                      // VK_LWIN
        126 => 92,                                      // VK_RWIN
        127 => 93,                                      // VK_APPS (ContextMenu)
        183..=194 => 124 + (native_key_code - 8 - 183), // F13..F24
        _ => return None,
    };
    Some(vk)
}

fn dispatch_ime(host: &BrowserHost, ime: &ImeCommand, tracker: &Mutex<ImeTracker>) {
    match ime {
        ImeCommand::SetComposition {
            text,
            underlines,
            replacement_range,
            selection_range,
        } => {
            let cef_text = CefString::from(text.as_str());
            let cef_underlines: Vec<CompositionUnderline> =
                underlines.iter().map(to_cef_underline).collect();
            let rep = to_cef_range(*replacement_range);
            let default_sel = Utf16Range::collapsed(utf16_len(text));
            let sel = to_cef_range(Some(selection_range.unwrap_or(default_sel)));
            tracker.lock().unwrap().composing = !text.is_empty();
            host.ime_set_composition(
                Some(&cef_text),
                Some(&cef_underlines),
                Some(&rep),
                Some(&sel),
            );
        }
        ImeCommand::CommitText {
            text,
            replacement_range,
            relative_cursor_pos,
        } => {
            let cef_text = CefString::from(text.as_str());
            let rep = to_cef_range(*replacement_range);
            tracker.lock().unwrap().composing = false;
            host.ime_commit_text(Some(&cef_text), Some(&rep), *relative_cursor_pos);
        }
        ImeCommand::FinishComposition { keep_selection } => {
            tracker.lock().unwrap().composing = false;
            host.ime_finish_composing_text(i32::from(*keep_selection));
        }
        ImeCommand::CancelComposition => {
            tracker.lock().unwrap().composing = false;
            host.ime_cancel_composition();
        }
    }
}

fn dispatch_edit(
    browser: &Browser,
    host: &BrowserHost,
    edit: &EditCommand,
    tracker: &Mutex<ImeTracker>,
    emit: impl Fn(Update),
) {
    let frame = browser.focused_frame().or_else(|| browser.main_frame());
    match edit {
        EditCommand::Copy => {
            if let Some(frame) = frame {
                frame.copy();
            }
            if let Some(text) = tracker.lock().unwrap().copyable_selected_text() {
                emit(Update::ClipboardText(text));
            }
        }
        EditCommand::Cut => {
            let text = {
                let state = tracker.lock().unwrap();
                if state.is_editable() {
                    state.copyable_selected_text()
                } else {
                    None
                }
            };
            // Do not delete a selection we cannot hand to the clipboard.
            if let (Some(text), Some(frame)) = (text, frame) {
                frame.cut();
                emit(Update::ClipboardText(text));
            }
        }
        EditCommand::Paste {
            text,
            plain_text: _,
        } => {
            if text.is_empty() {
                return;
            }
            tracker.lock().unwrap().composing = false;
            let cef_text = CefString::from(text.as_str());
            host.ime_commit_text(Some(&cef_text), Some(&INVALID_CEF_RANGE), 0);
        }
        EditCommand::SelectAll => {
            if let Some(frame) = frame {
                frame.select_all();
            }
        }
        EditCommand::Delete => {
            if let Some(frame) = frame {
                frame.del();
            }
        }
        EditCommand::Undo => {
            if let Some(frame) = frame {
                frame.undo();
            }
        }
        EditCommand::Redo => {
            if let Some(frame) = frame {
                frame.redo();
            }
        }
    }
}

fn dispatch_drag(host: &BrowserHost, drag: &TextDrag) {
    let copy_op = DragOperationsMask::from(sys::cef_drag_operations_mask_t::DRAG_OPERATION_COPY);
    match drag {
        TextDrag::Enter {
            x,
            y,
            modifiers,
            text,
        } => {
            let Some(mut data) = drag_data_create() else {
                return;
            };
            let cef_text = CefString::from(text.as_str());
            data.set_fragment_text(Some(&cef_text));
            let event = MouseEvent {
                x: *x,
                y: *y,
                modifiers: *modifiers,
            };
            host.drag_target_drag_enter(Some(&mut data), Some(&event), copy_op);
        }
        TextDrag::Over { x, y, modifiers } => {
            let event = MouseEvent {
                x: *x,
                y: *y,
                modifiers: *modifiers,
            };
            host.drag_target_drag_over(Some(&event), copy_op);
        }
        TextDrag::Leave => host.drag_target_drag_leave(),
        TextDrag::Drop { x, y, modifiers } => {
            let event = MouseEvent {
                x: *x,
                y: *y,
                modifiers: *modifiers,
            };
            host.drag_target_drop(Some(&event));
        }
    }
}

pub fn virtual_key(key: &str) -> i32 {
    match key {
        "backspace" => 8,
        "tab" => 9,
        "enter" => 13,
        "escape" => 27,
        "space" => 32,
        "pageup" => 33,
        "pagedown" => 34,
        "end" => 35,
        "home" => 36,
        "left" => 37,
        "up" => 38,
        "right" => 39,
        "down" => 40,
        "insert" => 45,
        "delete" => 46,
        "f1" => 112,
        "f2" => 113,
        "f3" => 114,
        "f4" => 115,
        "f5" => 116,
        "f6" => 117,
        "f7" => 118,
        "f8" => 119,
        "f9" => 120,
        "f10" => 121,
        "f11" => 122,
        "f12" => 123,
        // Punctuation must never alias navigation keys (e.g. '.' is 46,
        // which is VK_DELETE). Printable characters arrive via IME or CHAR.
        _ if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => {
            key.as_bytes()[0].to_ascii_uppercase().into()
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_selection_is_cleared_without_sending_or_cutting_partial_text() {
        let tracker = Mutex::new(ImeTracker::default());
        let range = Range {
            from: 0,
            to: 300_000,
        };
        let text = CefString::from("a".repeat(300_000).as_str());
        handle_text_selection_changed(Some(&text), Some(&range), &tracker, |event| {
            assert!(matches!(event, Update::Selection(s) if s.selected_text.is_none()));
        });
        assert!(tracker.lock().unwrap().copyable_selected_text().is_none());
    }

    #[test]
    fn punctuation_cannot_become_a_navigation_key() {
        for key in ["!", "(", ")", ".", "%", "#", "é", "日", "€"] {
            assert_eq!(virtual_key(key), 0);
        }
        assert_eq!(virtual_key("delete"), 46);
        assert_eq!(virtual_key("insert"), 45);
        assert_eq!(virtual_key("space"), 32);
        assert_eq!(virtual_key("a"), 65);
        assert_eq!(virtual_key("f5"), 116);
    }

    #[test]
    fn none_replacement_range_uses_cef_invalid_sentinel() {
        let invalid = to_cef_range(None);
        assert_eq!(invalid.from, u32::MAX);
        assert_eq!(invalid.to, u32::MAX);

        let valid = to_cef_range(Some(Utf16Range::new(2, 6)));
        assert_eq!(valid.from, 2);
        assert_eq!(valid.to, 6);
    }

    #[test]
    fn native_key_codes_and_characters_populate_kvm_scancodes_without_aliasing() {
        // Letters, digits, and OEM punctuation carry Linux XKB hardware codes (evdev + 8).
        assert_eq!(fallback_native_key_code("a"), 38);
        assert_eq!(fallback_native_key_code("/"), 61);
        assert_eq!(fallback_native_key_code("?"), 61);
        assert_eq!(fallback_native_key_code("-"), 20);
        assert_eq!(fallback_native_key_code("."), 60);
        assert_eq!(fallback_native_key_code("enter"), 36);
        assert_eq!(fallback_native_key_code("shift"), 50);
        assert_eq!(fallback_native_key_code("control"), 37);

        // Native codes resolve to exact Windows OEM & modifier VKs without aliasing VK_DELETE (46).
        assert_eq!(virtual_key_for_native_code(38), Some(65)); // KeyA
        assert_eq!(virtual_key_for_native_code(60), Some(190)); // Period -> VK_OEM_PERIOD, never 46
        assert_eq!(virtual_key_for_native_code(61), Some(191)); // Slash -> VK_OEM_2
        assert_eq!(virtual_key_for_native_code(20), Some(189)); // Minus -> VK_OEM_MINUS
        assert_eq!(virtual_key_for_native_code(50), Some(16)); // ShiftLeft -> VK_SHIFT
        assert_eq!(virtual_key_for_native_code(37), Some(17)); // ControlLeft -> VK_CONTROL
        assert_eq!(virtual_key_for_native_code(64), Some(18)); // AltLeft -> VK_MENU
        assert_eq!(virtual_key_for_native_code(133), Some(91)); // SuperLeft -> VK_LWIN
        assert_eq!(virtual_key_for_native_code(119), Some(46)); // Delete -> VK_DELETE

        // RAWKEYDOWN characters preserve shifted symbol and unmodified base character.
        let shifted_slash = KeyInput {
            down: true,
            repeat: false,
            key: "?".into(),
            text: "?".into(),
            modifiers: sys::cef_event_flags_t::EVENTFLAG_SHIFT_DOWN.0,
            emit_char: true,
            native_key_code: 61,
        };
        assert_eq!(
            key_event_characters(&shifted_slash, shifted_slash.modifiers),
            (b'?' as u16, b'/' as u16)
        );

        let upper_a = KeyInput {
            down: true,
            repeat: false,
            key: "a".into(),
            text: String::new(),
            modifiers: sys::cef_event_flags_t::EVENTFLAG_SHIFT_DOWN.0,
            emit_char: false,
            native_key_code: 38,
        };
        assert_eq!(
            key_event_characters(&upper_a, upper_a.modifiers),
            (b'A' as u16, b'a' as u16)
        );
    }
}

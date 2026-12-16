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
use omasium::{Input, Pointer, Update};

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
        } => {
            let event = MouseEvent {
                x: *x,
                y: *y,
                modifiers: *modifiers,
            };
            match *action {
                Pointer::Move | Pointer::Leave => host.send_mouse_move_event(
                    Some(&event),
                    i32::from(matches!(action, Pointer::Leave)),
                ),
                Pointer::Left { up, count } => host.send_mouse_click_event(
                    Some(&event),
                    MouseButtonType::LEFT,
                    i32::from(up),
                    count,
                ),
                Pointer::Scroll { dx, dy } => host.send_mouse_wheel_event(Some(&event), dx, dy),
            }
        }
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
    let mut event = KeyEvent {
        type_: if key.down {
            KeyEventType::RAWKEYDOWN
        } else {
            KeyEventType::KEYUP
        },
        windows_key_code: virtual_key(&key.key),
        modifiers,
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
}

//! Toolkit-independent keyboard, text input, IME composition, focus ownership,
//! clipboard and geometry translation logic for Omasium Phase 2.6.
//!
//! Privacy invariant: composed text, key text, selection text and clipboard
//! payloads are never formatted in `Debug` output or emitted to logs.
use std::fmt;
use std::ops::Range;

use serde::{Deserialize, Serialize};

/// Keep text and clipboard payloads bounded to 256 KiB even though the shared
/// transport allows larger accessibility tree deltas.
pub const TEXT_MESSAGE_LIMIT: usize = 256 * 1024;

/// Leave space for the enclosing control/event, ranges and underline. Check
/// escaped length for long strings so a paste cannot tear down the transport.
pub fn text_fits_message(text: &str) -> bool {
    const BUDGET: usize = TEXT_MESSAGE_LIMIT - 1024;
    text.len() <= (BUDGET - 2) / 6
        || (text.len() <= BUDGET
            && serde_json::to_vec(text).is_ok_and(|bytes| bytes.len() <= BUDGET))
}

/// Chromium `cef_event_flags_t` bit positions (shared without linking `libcef`
/// into the GPUI window binary).
pub mod event_flags {
    pub const NONE: u32 = 0;
    pub const CAPS_LOCK_ON: u32 = 1 << 0;
    pub const SHIFT_DOWN: u32 = 1 << 1;
    pub const CONTROL_DOWN: u32 = 1 << 2;
    pub const ALT_DOWN: u32 = 1 << 3;
    pub const LEFT_MOUSE_BUTTON: u32 = 1 << 4;
    pub const MIDDLE_MOUSE_BUTTON: u32 = 1 << 5;
    pub const RIGHT_MOUSE_BUTTON: u32 = 1 << 6;
    pub const COMMAND_DOWN: u32 = 1 << 7;
    pub const ALTGR_DOWN: u32 = 1 << 12;
    pub const IS_REPEAT: u32 = 1 << 13;
}

/// CEF's `CefRange::InvalidRange()` sentinel (`UINT32_MAX`).
pub const CEF_INVALID_RANGE: (u32, u32) = (u32::MAX, u32::MAX);

/// Normalized range measured in UTF-16 code units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Utf16Range {
    pub start: usize,
    pub end: usize,
}

impl Utf16Range {
    pub fn new(a: usize, b: usize) -> Self {
        if a <= b {
            Self { start: a, end: b }
        } else {
            Self { start: b, end: a }
        }
    }

    pub fn collapsed(offset: usize) -> Self {
        Self {
            start: offset,
            end: offset,
        }
    }

    pub fn from_range(range: Range<usize>) -> Self {
        Self::new(range.start, range.end)
    }

    pub fn to_range(self) -> Range<usize> {
        self.start..self.end
    }

    pub fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(self) -> bool {
        self.start == self.end
    }

    pub fn clamped(self, max_utf16: usize) -> Self {
        Self {
            start: self.start.min(max_utf16),
            end: self.end.min(max_utf16),
        }
    }

    /// Convert to CEF `(from, to)` u32 bounds, saturating before `u32::MAX` so
    /// valid ranges never collide with `CefRange::InvalidRange()`.
    pub fn to_cef_bounds(self) -> (u32, u32) {
        let cap = (u32::MAX - 1) as usize;
        (self.start.min(cap) as u32, self.end.min(cap) as u32)
    }

    /// Convert from CEF `(from, to)`, returning `None` for invalid sentinel ranges.
    pub fn from_cef_bounds(from: u32, to: u32) -> Option<Self> {
        if from == u32::MAX || to == u32::MAX {
            return None;
        }
        Some(Self::new(from as usize, to as usize))
    }
}

/// Length of a UTF-8 string in UTF-16 code units (BMP = 1, astral/emoji = 2).
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Convert a UTF-16 code unit offset into a safe UTF-8 byte boundary in `text`.
///
/// If `utf16_offset` lands on the trailing surrogate of a non-BMP scalar value,
/// it snaps cleanly to the start of that scalar value rather than panicking.
/// Offsets beyond the end clamp to `text.len()`.
pub fn utf16_offset_to_utf8_byte(text: &str, utf16_offset: usize) -> usize {
    let mut seen = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if seen >= utf16_offset {
            return byte_idx;
        }
        let next = seen + ch.len_utf16();
        if utf16_offset < next {
            // Mid-surrogate offset: snap to scalar start.
            return byte_idx;
        }
        seen = next;
    }
    text.len()
}

/// Convert a UTF-8 byte offset (clamped to a valid char boundary) into UTF-16 code units.
pub fn utf8_byte_to_utf16_offset(text: &str, byte_offset: usize) -> usize {
    let target = byte_offset.min(text.len());
    let mut utf16 = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if byte_idx >= target {
            break;
        }
        utf16 += ch.len_utf16();
    }
    utf16
}

/// Convert a UTF-16 range to a valid UTF-8 byte range and the adjusted UTF-16 range
/// snapped to scalar boundaries.
pub fn slice_utf16(text: &str, range: Utf16Range) -> (String, Utf16Range) {
    let max_u16 = utf16_len(text);
    let clamped = range.clamped(max_u16);
    let start_byte = utf16_offset_to_utf8_byte(text, clamped.start);
    let mut end_byte = utf16_offset_to_utf8_byte(text, clamped.end);
    if end_byte < start_byte {
        end_byte = start_byte;
    }
    let adjusted = Utf16Range::new(
        utf8_byte_to_utf16_offset(text, start_byte),
        utf8_byte_to_utf16_offset(text, end_byte),
    );
    (text[start_byte..end_byte].to_owned(), adjusted)
}

/// Logical rectangle in CEF view coordinates (DIPs relative to the web view origin).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Candidate rectangles and rendered page bounds use the same logical units.
pub use crate::PageBounds as PageRect;

/// Translate a CEF view-local rectangle into GPUI window logical coordinates
/// using the explicitly measured `page_bounds`.
///
/// The returned rectangle is clamped within `page_bounds` so candidate windows
/// never drift above the address bar, into a side rail, or outside the surface.
pub fn view_rect_to_window(rect: ViewRect, page_bounds: PageRect) -> PageRect {
    let min_x = page_bounds.x;
    let min_y = page_bounds.y;
    let max_x = page_bounds.x + page_bounds.width.max(0.0);
    let max_y = page_bounds.y + page_bounds.height.max(0.0);

    let raw_x = page_bounds.x + rect.x as f32;
    let raw_y = page_bounds.y + rect.y as f32;
    let x = raw_x.clamp(min_x, max_x);
    let y = raw_y.clamp(min_y, max_y);

    let max_w = (max_x - x).max(0.0);
    let max_h = (max_y - y).max(0.0);
    let width = (rect.width.max(1) as f32).min(max_w);
    let height = (rect.height.max(1) as f32).min(max_h);

    PageRect {
        x,
        y,
        width,
        height,
    }
}

/// Translate a GPUI window logical point into CEF view-local coordinates using
/// the measured `page_bounds`.
pub fn window_point_to_view(x: f32, y: f32, page_bounds: PageRect) -> (i32, i32) {
    (
        (x - page_bounds.x).round() as i32,
        (y - page_bounds.y).round() as i32,
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnderlineStyle {
    #[default]
    Solid,
    Dot,
    Dash,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImeUnderline {
    pub range: Utf16Range,
    pub thick: bool,
    pub style: UnderlineStyle,
}

/// Key event payload sent across the private IPC socket.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyInput {
    pub down: bool,
    pub repeat: bool,
    pub key: String,
    pub text: String,
    pub modifiers: u32,
    /// True only when the helper should synthesize a `CHAR` event from `text`.
    /// Suppressed whenever the platform text handler supplies the text.
    pub emit_char: bool,
    /// Layout-independent Linux XKB/X11 hardware keycode (`evdev + 8`) so Chromium
    /// populates W3C `KeyboardEvent.code` for KVM consoles, web terminals, and games.
    #[serde(default)]
    pub native_key_code: i32,
}

impl fmt::Debug for KeyInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyInput")
            .field("down", &self.down)
            .field("repeat", &self.repeat)
            .field("key", &self.key)
            .field("text_len", &self.text.len())
            .field("modifiers", &self.modifiers)
            .field("emit_char", &self.emit_char)
            .field("native_key_code", &self.native_key_code)
            .finish()
    }
}

/// Explicit CEF IME commands corresponding to `CefBrowserHost::Ime*`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImeCommand {
    SetComposition {
        text: String,
        underlines: Vec<ImeUnderline>,
        replacement_range: Option<Utf16Range>,
        selection_range: Option<Utf16Range>,
    },
    CommitText {
        text: String,
        replacement_range: Option<Utf16Range>,
        relative_cursor_pos: i32,
    },
    FinishComposition {
        keep_selection: bool,
    },
    CancelComposition,
}

impl fmt::Debug for ImeCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SetComposition {
                text,
                underlines,
                replacement_range,
                selection_range,
            } => f
                .debug_struct("SetComposition")
                .field("utf16_len", &utf16_len(text))
                .field("underlines", &underlines.len())
                .field("replacement_range", replacement_range)
                .field("selection_range", selection_range)
                .finish(),
            Self::CommitText {
                text,
                replacement_range,
                relative_cursor_pos,
            } => f
                .debug_struct("CommitText")
                .field("utf16_len", &utf16_len(text))
                .field("replacement_range", replacement_range)
                .field("relative_cursor_pos", relative_cursor_pos)
                .finish(),
            Self::FinishComposition { keep_selection } => f
                .debug_struct("FinishComposition")
                .field("keep_selection", keep_selection)
                .finish(),
            Self::CancelComposition => f.write_str("CancelComposition"),
        }
    }
}

/// Explicit clipboard and editing actions routed to the focused page frame.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditCommand {
    Copy,
    Cut,
    Paste { text: String, plain_text: bool },
    SelectAll,
    Delete,
    Undo,
    Redo,
}

impl fmt::Debug for EditCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Copy => f.write_str("Copy"),
            Self::Cut => f.write_str("Cut"),
            Self::Paste { text, plain_text } => f
                .debug_struct("Paste")
                .field("utf16_len", &utf16_len(text))
                .field("plain_text", plain_text)
                .finish(),
            Self::SelectAll => f.write_str("SelectAll"),
            Self::Delete => f.write_str("Delete"),
            Self::Undo => f.write_str("Undo"),
            Self::Redo => f.write_str("Redo"),
        }
    }
}

/// Plain-text drag-and-drop transitions into the web view.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextDrag {
    Enter {
        x: i32,
        y: i32,
        modifiers: u32,
        text: String,
    },
    Over {
        x: i32,
        y: i32,
        modifiers: u32,
    },
    Leave,
    Drop {
        x: i32,
        y: i32,
        modifiers: u32,
    },
}

impl fmt::Debug for TextDrag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Enter {
                x,
                y,
                modifiers,
                text,
            } => f
                .debug_struct("Enter")
                .field("x", x)
                .field("y", y)
                .field("modifiers", modifiers)
                .field("text_len", &text.len())
                .finish(),
            Self::Over { x, y, modifiers } => f
                .debug_struct("Over")
                .field("x", x)
                .field("y", y)
                .field("modifiers", modifiers)
                .finish(),
            Self::Leave => f.write_str("Leave"),
            Self::Drop { x, y, modifiers } => f
                .debug_struct("Drop")
                .field("x", x)
                .field("y", y)
                .field("modifiers", modifiers)
                .finish(),
        }
    }
}

/// CEF `TextInputMode` mirrored to GPUI without exposing `libcef` types.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextInputModeState {
    #[default]
    Default,
    None,
    Text,
    Tel,
    Url,
    Email,
    Numeric,
    Decimal,
    Search,
}

impl TextInputModeState {
    pub fn is_editable(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Cached selection update reported by CEF `OnTextSelectionChanged`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionSnapshot {
    pub range: Option<Utf16Range>,
    /// Always `None` for password fields or empty selections.
    pub selected_text: Option<String>,
    pub password_masked: bool,
}

impl fmt::Debug for SelectionSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SelectionSnapshot")
            .field("range", &self.range)
            .field("has_text", &self.selected_text.is_some())
            .field("password_masked", &self.password_masked)
            .finish()
    }
}

/// Composition range and per-code-unit view rects from CEF `OnImeCompositionRangeChanged`.
#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositionRangeSnapshot {
    pub range: Utf16Range,
    pub character_bounds: Vec<ViewRect>,
}

/// Explicit single focus owner across browser chrome and web surfaces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FocusOwner {
    #[default]
    None,
    Address,
    Overlay,
    Page,
    Popup,
}

impl FocusOwner {
    pub fn is_web(self) -> bool {
        matches!(self, Self::Page | Self::Popup)
    }

    pub fn is_browser_chrome(self) -> bool {
        matches!(self, Self::Address | Self::Overlay)
    }
}

/// Saved web target suspended when opening a browser surface (address bar or overlay).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SuspendedFocusTarget {
    pub owner: FocusOwner,
    pub document: u64,
}

/// Action to apply to an in-flight IME composition when focus changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompositionBoundary {
    None,
    Finish,
    Cancel,
}

/// Output of an explicit focus transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FocusTransition {
    pub owner: FocusOwner,
    pub cef_focus: Option<bool>,
    pub composition: CompositionBoundary,
    pub page_input_enabled: bool,
    pub restored_web_target: bool,
}

/// Explicit single-owner focus state machine shared across the address editor,
/// browser overlays (Phase 2.5), main page and popup widgets.
#[derive(Clone, Debug, Default)]
pub struct FocusController {
    owner: FocusOwner,
    suspended: Option<SuspendedFocusTarget>,
    window_active: bool,
    document: u64,
    popup_open: bool,
    cef_focused: bool,
}

impl FocusController {
    pub fn new(window_active: bool) -> Self {
        Self {
            window_active,
            ..Default::default()
        }
    }

    pub fn owner(&self) -> FocusOwner {
        self.owner
    }

    pub fn suspended(&self) -> Option<SuspendedFocusTarget> {
        self.suspended
    }

    pub fn document(&self) -> u64 {
        self.document
    }

    pub fn page_input_enabled(&self) -> bool {
        self.window_active && self.owner.is_web() && self.document > 0
    }

    fn transition(
        &mut self,
        next_owner: FocusOwner,
        composition: CompositionBoundary,
        restored_web_target: bool,
    ) -> FocusTransition {
        self.owner = next_owner;
        let want_cef = self.page_input_enabled();
        let cef_focus = if want_cef != self.cef_focused {
            self.cef_focused = want_cef;
            Some(want_cef)
        } else {
            None
        };
        FocusTransition {
            owner: self.owner,
            cef_focus,
            composition,
            page_input_enabled: want_cef,
            restored_web_target,
        }
    }

    pub fn focus_page(&mut self, document: u64) -> FocusTransition {
        self.document = document;
        self.suspended = None;
        self.transition(FocusOwner::Page, CompositionBoundary::None, false)
    }

    pub fn focus_popup(&mut self, document: u64, popup_open: bool) -> FocusTransition {
        self.document = document;
        self.popup_open = popup_open;
        self.suspended = None;
        let next = if popup_open {
            FocusOwner::Popup
        } else {
            FocusOwner::Page
        };
        self.transition(next, CompositionBoundary::None, false)
    }

    /// Explicitly suspend web input when opening or focusing the address editor.
    pub fn focus_address(&mut self, composing: bool) -> FocusTransition {
        if self.owner.is_web() && self.document > 0 {
            self.suspended = Some(SuspendedFocusTarget {
                owner: self.owner,
                document: self.document,
            });
        }
        let composition = if self.owner.is_web() && composing {
            CompositionBoundary::Finish
        } else {
            CompositionBoundary::None
        };
        self.transition(FocusOwner::Address, composition, false)
    }

    /// Explicitly suspend web input when opening a browser overlay / palette / dialog.
    pub fn open_overlay(&mut self, composing: bool) -> FocusTransition {
        if self.owner.is_web() && self.document > 0 {
            self.suspended = Some(SuspendedFocusTarget {
                owner: self.owner,
                document: self.document,
            });
        }
        let composition = if self.owner.is_web() && composing {
            CompositionBoundary::Finish
        } else {
            CompositionBoundary::None
        };
        self.transition(FocusOwner::Overlay, composition, false)
    }

    /// Restore the previously suspended web target only if its document and
    /// popup state are still valid.
    pub fn restore_from_chrome(&mut self, from: FocusOwner) -> FocusTransition {
        if self.owner != from {
            return FocusTransition {
                owner: self.owner,
                cef_focus: None,
                composition: CompositionBoundary::None,
                page_input_enabled: self.page_input_enabled(),
                restored_web_target: false,
            };
        }
        let target = self.suspended.take();
        if let Some(target) = target
            && target.document == self.document
            && self.document > 0
        {
            let valid_owner = match target.owner {
                FocusOwner::Page => Some(FocusOwner::Page),
                FocusOwner::Popup if self.popup_open => Some(FocusOwner::Popup),
                _ => None,
            };
            if let Some(next_owner) = valid_owner {
                return self.transition(next_owner, CompositionBoundary::None, true);
            }
        }
        self.transition(FocusOwner::None, CompositionBoundary::None, false)
    }

    pub fn set_window_active(&mut self, active: bool, composing: bool) -> FocusTransition {
        let was_active = self.window_active;
        self.window_active = active;
        let composition = if was_active && !active && self.owner.is_web() && composing {
            CompositionBoundary::Finish
        } else {
            CompositionBoundary::None
        };
        self.transition(self.owner, composition, false)
    }

    pub fn set_popup_open(&mut self, open: bool, composing: bool) -> FocusTransition {
        self.popup_open = open;
        if !open {
            if self.suspended.is_some_and(|t| t.owner == FocusOwner::Popup) {
                self.suspended = None;
            }
            if self.owner == FocusOwner::Popup {
                let composition = if composing {
                    CompositionBoundary::Cancel
                } else {
                    CompositionBoundary::None
                };
                return self.transition(FocusOwner::Page, composition, false);
            }
        }
        self.transition(self.owner, CompositionBoundary::None, false)
    }

    /// Document navigation invalidates suspended focus targets from the prior document.
    pub fn on_document_committed(&mut self, document: u64, composing: bool) -> FocusTransition {
        let changed = self.document != document;
        self.document = document;
        if changed {
            self.popup_open = false;
            if self.suspended.is_some_and(|t| t.document != document) {
                self.suspended = None;
            }
            if self.owner == FocusOwner::Popup {
                self.owner = FocusOwner::Page;
            }
        }
        let composition = if changed && composing {
            CompositionBoundary::Cancel
        } else {
            CompositionBoundary::None
        };
        self.transition(self.owner, composition, false)
    }

    /// Session close, load failure, or renderer exit invalidates web focus and suspended targets.
    pub fn on_document_invalidated(&mut self, composing: bool) -> FocusTransition {
        self.document = 0;
        self.popup_open = false;
        self.suspended = None;
        let next = if self.owner.is_web() {
            FocusOwner::None
        } else {
            self.owner
        };
        let composition = if composing {
            CompositionBoundary::Cancel
        } else {
            CompositionBoundary::None
        };
        self.transition(next, composition, false)
    }
}

/// Non-blocking local mirror of CEF's IME composition, selection and caret bounds.
///
/// GPUI's `EntityInputHandler` queries run synchronously inside Wayland/platform
/// callbacks and must never block on a round-trip to the CEF helper process.
#[derive(Clone, Default)]
pub struct PageImeState {
    document: u64,
    text_input_mode: TextInputModeState,
    selection: Utf16Range,
    selection_reversed: bool,
    selected_text: Option<String>,
    password_masked: bool,
    marked_text: Option<String>,
    marked_range: Option<Utf16Range>,
    composition_range: Option<Utf16Range>,
    character_bounds: Vec<ViewRect>,
    last_caret_rect: Option<ViewRect>,
}

impl fmt::Debug for PageImeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageImeState")
            .field("document", &self.document)
            .field("text_input_mode", &self.text_input_mode)
            .field("selection", &self.selection)
            .field("marked_range", &self.marked_range)
            .field("composition_range", &self.composition_range)
            .field("character_bounds_len", &self.character_bounds.len())
            .field("password_masked", &self.password_masked)
            .finish()
    }
}

impl PageImeState {
    pub fn document(&self) -> u64 {
        self.document
    }

    pub fn is_composing(&self) -> bool {
        self.marked_range.is_some()
    }

    pub fn text_input_mode(&self) -> TextInputModeState {
        self.text_input_mode
    }

    pub fn is_password_masked(&self) -> bool {
        self.password_masked
    }

    pub fn on_document_changed(&mut self, document: u64) {
        self.document = document;
        self.text_input_mode = TextInputModeState::Default;
        self.selection = Utf16Range::collapsed(0);
        self.selection_reversed = false;
        self.selected_text = None;
        self.password_masked = false;
        self.marked_text = None;
        self.marked_range = None;
        self.composition_range = None;
        self.character_bounds.clear();
        self.last_caret_rect = None;
    }

    pub fn on_selection_changed(&mut self, document: u64, snapshot: SelectionSnapshot) -> bool {
        if document != self.document {
            return false;
        }
        if let Some(range) = snapshot.range {
            self.selection = range;
            self.selection_reversed = false;
        }
        self.password_masked = snapshot.password_masked;
        self.selected_text = if snapshot.password_masked {
            None
        } else {
            snapshot.selected_text
        };
        true
    }

    pub fn on_composition_range_changed(
        &mut self,
        document: u64,
        snapshot: CompositionRangeSnapshot,
    ) -> bool {
        if document != self.document {
            return false;
        }
        if let Some(last) = snapshot.character_bounds.last().copied() {
            self.last_caret_rect = Some(last);
        }
        self.composition_range = Some(snapshot.range);
        self.character_bounds = snapshot.character_bounds;
        true
    }

    pub fn on_text_input_mode_changed(&mut self, document: u64, mode: TextInputModeState) -> bool {
        if document != self.document {
            return false;
        }
        self.text_input_mode = mode;
        if mode == TextInputModeState::None {
            self.marked_text = None;
            self.marked_range = None;
            self.composition_range = None;
            self.character_bounds.clear();
        }
        true
    }

    pub fn selected_text_range(&self) -> Option<(Utf16Range, bool)> {
        if self.document == 0 {
            return None;
        }
        Some((self.selection, self.selection_reversed))
    }

    pub fn marked_text_range(&self) -> Option<Utf16Range> {
        if self.document == 0 {
            return None;
        }
        self.marked_range
    }

    /// Return cached text for a UTF-16 range without blocking on CEF.
    /// Serves active preedit text or cached non-password selection text.
    pub fn text_for_range(&self, range: Utf16Range) -> Option<(String, Utf16Range)> {
        if self.document == 0 || self.password_masked {
            return None;
        }
        if let (Some(marked), Some(marked_range)) = (&self.marked_text, self.marked_range)
            && range.start >= marked_range.start
            && range.end <= marked_range.end
        {
            let local = Utf16Range::new(
                range.start - marked_range.start,
                range.end - marked_range.start,
            );
            let (slice, adjusted_local) = slice_utf16(marked, local);
            let adjusted = Utf16Range::new(
                marked_range.start + adjusted_local.start,
                marked_range.start + adjusted_local.end,
            );
            return Some((slice, adjusted));
        }
        if let Some(selected) = &self.selected_text
            && !self.selection.is_empty()
            && range.start >= self.selection.start
            && range.end <= self.selection.end
        {
            let local = Utf16Range::new(
                range.start - self.selection.start,
                range.end - self.selection.start,
            );
            let (slice, adjusted_local) = slice_utf16(selected, local);
            let adjusted = Utf16Range::new(
                self.selection.start + adjusted_local.start,
                self.selection.start + adjusted_local.end,
            );
            return Some((slice, adjusted));
        }
        None
    }

    /// Map GPUI `EntityInputHandler::replace_and_mark_text_in_range` to an explicit
    /// CEF IME command while updating the local mirror synchronously.
    pub fn replace_and_mark_text(
        &mut self,
        replacement_range: Option<Utf16Range>,
        new_text: &str,
        new_selected_range: Option<Utf16Range>,
    ) -> ImeCommand {
        let len_u16 = utf16_len(new_text);
        if len_u16 == 0 {
            let was_marked = self.marked_range.take();
            self.marked_text = None;
            self.composition_range = None;
            self.character_bounds.clear();
            if let Some(marked) = was_marked {
                self.selection = Utf16Range::collapsed(marked.start);
                return ImeCommand::CancelComposition;
            }
            return ImeCommand::CommitText {
                text: String::new(),
                replacement_range,
                relative_cursor_pos: 0,
            };
        }

        let base = replacement_range
            .map(|r| r.start)
            .or_else(|| self.marked_range.map(|r| r.start))
            .unwrap_or(self.selection.start);
        let rel_sel = new_selected_range
            .map(|r| r.clamped(len_u16))
            .unwrap_or_else(|| Utf16Range::collapsed(len_u16));

        self.marked_text = Some(new_text.to_owned());
        self.marked_range = Some(Utf16Range::new(base, base + len_u16));
        self.selection = Utf16Range::new(base + rel_sel.start, base + rel_sel.end);
        self.selection_reversed = false;
        self.selected_text = None;

        let underlines = vec![ImeUnderline {
            range: Utf16Range::new(0, len_u16),
            thick: false,
            style: UnderlineStyle::Solid,
        }];

        ImeCommand::SetComposition {
            text: new_text.to_owned(),
            underlines,
            replacement_range,
            selection_range: Some(rel_sel),
        }
    }

    /// Map GPUI `EntityInputHandler::replace_text_in_range` to an explicit CEF IME command.
    ///
    /// On Wayland, GPUI cancels an active composition by calling
    /// `replace_text_in_range(Some(marked), "")`. Recognize that pattern and emit
    /// `ImeCommand::CancelComposition` so Chromium discards the preedit cleanly.
    pub fn replace_text(
        &mut self,
        replacement_range: Option<Utf16Range>,
        text: &str,
    ) -> ImeCommand {
        let was_marked = self.marked_range.take();
        self.marked_text = None;
        self.composition_range = None;
        self.character_bounds.clear();

        if text.is_empty()
            && let Some(marked) = was_marked
            && (replacement_range.is_none() || replacement_range == Some(marked))
        {
            self.selection = Utf16Range::collapsed(marked.start);
            self.selection_reversed = false;
            self.selected_text = None;
            return ImeCommand::CancelComposition;
        }

        let insert_u16 = utf16_len(text);
        let base = replacement_range
            .map(|r| r.start)
            .or_else(|| was_marked.map(|r| r.start))
            .unwrap_or(self.selection.start);
        self.selection = Utf16Range::collapsed(base + insert_u16);
        self.selection_reversed = false;
        self.selected_text = None;

        // If the replacement range exactly matches the active composition range,
        // pass None so CEF replaces the composition directly without double-deleting.
        let effective_replacement = if was_marked.is_some() && replacement_range == was_marked {
            None
        } else {
            replacement_range
        };

        ImeCommand::CommitText {
            text: text.to_owned(),
            replacement_range: effective_replacement,
            relative_cursor_pos: 0,
        }
    }

    /// Map GPUI `EntityInputHandler::unmark_text` to `ImeFinishComposingText`.
    /// Idempotent when no composition is active.
    pub fn unmark_text(&mut self) -> Option<ImeCommand> {
        let marked = self.marked_range.take()?;
        self.marked_text = None;
        self.composition_range = None;
        self.character_bounds.clear();
        self.selection = Utf16Range::collapsed(marked.end);
        self.selection_reversed = false;
        Some(ImeCommand::FinishComposition {
            keep_selection: false,
        })
    }

    /// Explicitly cancel an active composition (e.g. Escape, document change, popup hide).
    pub fn cancel_composition(&mut self) -> Option<ImeCommand> {
        let marked = self.marked_range.take()?;
        self.marked_text = None;
        self.composition_range = None;
        self.character_bounds.clear();
        self.selection = Utf16Range::collapsed(marked.start);
        self.selection_reversed = false;
        Some(ImeCommand::CancelComposition)
    }

    /// Translate the requested UTF-16 range into GPUI window logical coordinates
    /// through the explicitly measured `page_bounds`.
    pub fn bounds_for_range(&self, range: Utf16Range, page_bounds: PageRect) -> Option<PageRect> {
        if self.document == 0 || page_bounds.width <= 0.0 || page_bounds.height <= 0.0 {
            return None;
        }
        if let Some(comp_range) = self.composition_range
            && !self.character_bounds.is_empty()
        {
            if range.start >= comp_range.start && range.start < comp_range.end {
                let idx = range.start - comp_range.start;
                if let Some(&rect) = self.character_bounds.get(idx) {
                    return Some(view_rect_to_window(rect, page_bounds));
                }
            }
            if range.start == comp_range.end
                && let Some(&last) = self.character_bounds.last()
            {
                let caret = ViewRect {
                    x: last.x.saturating_add(last.width),
                    y: last.y,
                    width: 1,
                    height: last.height.max(1),
                };
                return Some(view_rect_to_window(caret, page_bounds));
            }
            if let Some(&first) = self.character_bounds.first() {
                return Some(view_rect_to_window(first, page_bounds));
            }
        }
        if let Some(last) = self.last_caret_rect {
            return Some(view_rect_to_window(last, page_bounds));
        }
        // Fallback anchored inside the measured page bounds so the candidate window
        // stays attached to the web view before the first composition bounds arrive.
        Some(PageRect::new(page_bounds.x, page_bounds.y, 1.0, 18.0))
    }

    pub fn selection_bounds_for_range(
        &self,
        range: Utf16Range,
        page_bounds: PageRect,
    ) -> Vec<PageRect> {
        let Some(comp_range) = self.composition_range else {
            return self
                .bounds_for_range(range, page_bounds)
                .into_iter()
                .collect();
        };
        if self.character_bounds.is_empty() {
            return self
                .bounds_for_range(range, page_bounds)
                .into_iter()
                .collect();
        }
        let start = range.start.max(comp_range.start);
        let end = range.end.min(comp_range.end);
        if start >= end {
            return self
                .bounds_for_range(range, page_bounds)
                .into_iter()
                .collect();
        }
        self.character_bounds
            .iter()
            .enumerate()
            .filter_map(|(i, &rect)| {
                let pos = comp_range.start + i;
                (pos >= start && pos < end).then(|| view_rect_to_window(rect, page_bounds))
            })
            .collect()
    }

    pub fn character_index_for_point(
        &self,
        x: f32,
        y: f32,
        page_bounds: PageRect,
    ) -> Option<usize> {
        let comp_range = self.composition_range?;
        let (vx, vy) = window_point_to_view(x, y, page_bounds);
        for (idx, rect) in self.character_bounds.iter().enumerate() {
            let right = rect.x.saturating_add(rect.width.max(1));
            let bottom = rect.y.saturating_add(rect.height.max(1));
            if vx >= rect.x && vx <= right && vy >= rect.y && vy <= bottom {
                return Some(comp_range.start + idx);
            }
        }
        None
    }
}

/// Toolkit-independent keyboard modifier snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyModifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub platform: bool,
    pub altgr: bool,
    pub capslock: bool,
    pub repeat: bool,
}

impl KeyModifiers {
    pub fn is_subset_of_shift(self) -> bool {
        !self.control && !self.alt && !self.platform
    }

    pub fn to_cef_flags(self) -> u32 {
        let mut flags = event_flags::NONE;
        if self.capslock {
            flags |= event_flags::CAPS_LOCK_ON;
        }
        if self.shift {
            flags |= event_flags::SHIFT_DOWN;
        }
        if self.control {
            flags |= event_flags::CONTROL_DOWN;
        }
        if self.alt {
            flags |= event_flags::ALT_DOWN;
        }
        if self.platform {
            flags |= event_flags::COMMAND_DOWN;
        }
        if self.altgr {
            flags |= event_flags::ALTGR_DOWN;
        }
        if self.repeat {
            flags |= event_flags::IS_REPEAT;
        }
        flags
    }
}

/// Direct browser shortcuts owned by the trusted shell.
///
/// Explicitly leaves `Ctrl+Space` unreserved for the Wayland input method or site.
pub fn is_reserved_browser_shortcut(key: &str, modifiers: KeyModifiers) -> bool {
    let key = key.to_ascii_lowercase();
    if modifiers.control && !modifiers.alt && !modifiers.platform {
        return if modifiers.shift {
            matches!(key.as_str(), "i" | "d" | "+")
        } else {
            matches!(
                key.as_str(),
                "l" | "r" | "q" | "w" | "k" | "b" | "=" | "+" | "-" | "0"
            )
        };
    }
    if modifiers.alt && !modifiers.control && !modifiers.platform && !modifiers.shift {
        return matches!(key.as_str(), "left" | "right");
    }
    if !modifiers.control && !modifiers.alt && !modifiers.platform && !modifiers.shift {
        return matches!(key.as_str(), "f5" | "f11");
    }
    false
}

/// Matches GPUI's Linux platform text-input dispatch rule:
/// when an input handler is installed and only Shift (or no modifier) is active
/// with a non-control `key_char`, GPUI will invoke `EntityInputHandler::replace_text_in_range`.
pub fn platform_text_handler_will_insert(
    key_char: Option<&str>,
    modifiers: KeyModifiers,
    input_handler_active: bool,
) -> bool {
    input_handler_active
        && modifiers.is_subset_of_shift()
        && key_char.is_some_and(|s| !s.is_empty() && !s.chars().any(char::is_control))
}

/// Outcome of routing a keydown transition on the web surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyDownPlan {
    /// Do not forward to CEF (e.g. page input suspended or browser shortcut).
    Ignore,
    /// Send a key event (with `emit_char == false` whenever the platform text
    /// handler will supply the text, avoiding double insertion).
    SendKey(KeyInput),
}

/// Route a keydown event separately from text insertion.
pub fn plan_key_down(
    key: &str,
    key_char: Option<&str>,
    modifiers: KeyModifiers,
    input_handler_active: bool,
) -> KeyDownPlan {
    plan_key_down_with_code(key, key_char, modifiers, input_handler_active, 0)
}

/// Route a keydown event carrying a physical XKB/X11 `native_key_code` (`evdev + 8`).
pub fn plan_key_down_with_code(
    key: &str,
    key_char: Option<&str>,
    mut modifiers: KeyModifiers,
    input_handler_active: bool,
    native_key_code: i32,
) -> KeyDownPlan {
    if is_reserved_browser_shortcut(key, modifiers) {
        return KeyDownPlan::Ignore;
    }

    let printable = key_char
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(str::to_owned);

    // Windows-style emulated AltGr (Ctrl+Alt producing a non-ASCII printable char)
    // bypasses GPUI's `is_subset_of(&Modifiers::shift())` path, so mark ALTGR_DOWN
    // and let the helper synthesize the character once.
    let emulated_altgr = modifiers.control
        && modifiers.alt
        && !modifiers.platform
        && printable.as_deref().is_some_and(|s| !s.is_ascii());
    if emulated_altgr {
        modifiers.altgr = true;
    }

    let handled_by_text_input =
        platform_text_handler_will_insert(printable.as_deref(), modifiers, input_handler_active);

    let (text, emit_char) = if handled_by_text_input {
        // Platform `EntityInputHandler::replace_text_in_range` will insert this text.
        // Send ONLY the raw keydown transition to avoid double text.
        (String::new(), false)
    } else if key.eq_ignore_ascii_case("enter") && modifiers.is_subset_of_shift() {
        ("\r".to_owned(), true)
    } else if emulated_altgr {
        (printable.unwrap_or_default(), true)
    } else if !input_handler_active && modifiers.is_subset_of_shift() {
        let fallback = match key {
            "space" => " ".to_owned(),
            _ => printable.unwrap_or_default(),
        };
        let has_text = !fallback.is_empty();
        (fallback, has_text)
    } else {
        (String::new(), false)
    };

    KeyDownPlan::SendKey(KeyInput {
        down: true,
        repeat: modifiers.repeat,
        key: key.to_owned(),
        text,
        modifiers: modifiers.to_cef_flags(),
        emit_char,
        native_key_code,
    })
}

/// Route a keyup transition (never synthesizes characters).
pub fn plan_key_up(key: &str, modifiers: KeyModifiers) -> KeyInput {
    plan_key_up_with_code(key, modifiers, 0)
}

/// Route a keyup transition carrying a physical XKB/X11 `native_key_code` (`evdev + 8`).
pub fn plan_key_up_with_code(key: &str, modifiers: KeyModifiers, native_key_code: i32) -> KeyInput {
    KeyInput {
        down: false,
        repeat: false,
        key: key.to_owned(),
        text: String::new(),
        modifiers: modifiers.to_cef_flags(),
        emit_char: false,
        native_key_code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_budget_includes_json_escaping() {
        assert!(text_fits_message(&"日".repeat(65_536)));
        assert!(!text_fits_message(&"x".repeat(TEXT_MESSAGE_LIMIT)));
        assert!(!text_fits_message(&"\0".repeat(50_000)));
    }

    #[test]
    fn utf16_translation_handles_ascii_accents_cjk_and_emoji_surrogates() {
        let text = "aé日🦀z";
        // UTF-16 lengths: 'a'=1, 'é'=1, '日'=1, '🦀'=2, 'z'=1 => total 6
        assert_eq!(utf16_len(text), 6);
        assert_eq!(utf16_offset_to_utf8_byte(text, 0), 0);
        assert_eq!(utf16_offset_to_utf8_byte(text, 1), 1);
        assert_eq!(utf16_offset_to_utf8_byte(text, 2), 3); // 'é' is 2 UTF-8 bytes
        assert_eq!(utf16_offset_to_utf8_byte(text, 3), 6); // '日' is 3 UTF-8 bytes
        // Mid-surrogate offset 4 snaps to start of '🦀' (byte 6) without panicking.
        assert_eq!(utf16_offset_to_utf8_byte(text, 4), 6);
        assert_eq!(utf16_offset_to_utf8_byte(text, 5), 10); // '🦀' is 4 UTF-8 bytes
        assert_eq!(utf16_offset_to_utf8_byte(text, 6), 11);
        assert_eq!(utf16_offset_to_utf8_byte(text, 99), 11);

        let (slice, adjusted) = slice_utf16(text, Utf16Range::new(1, 5));
        assert_eq!(slice, "é日🦀");
        assert_eq!(adjusted, Utf16Range::new(1, 5));

        let (mid, mid_adj) = slice_utf16(text, Utf16Range::new(3, 4));
        assert_eq!(mid, "");
        assert_eq!(mid_adj, Utf16Range::new(3, 3));
    }

    #[test]
    fn cef_range_sentinel_roundtrip() {
        assert_eq!(
            Utf16Range::from_cef_bounds(CEF_INVALID_RANGE.0, CEF_INVALID_RANGE.1),
            None
        );
        assert_eq!(
            Utf16Range::from_cef_bounds(5, 2),
            Some(Utf16Range::new(2, 5))
        );
        assert_eq!(Utf16Range::new(2, 5).to_cef_bounds(), (2, 5));
        assert_ne!(
            Utf16Range::new(usize::MAX, usize::MAX).to_cef_bounds(),
            CEF_INVALID_RANGE
        );
    }

    #[test]
    fn printable_keydown_suppresses_char_when_text_handler_is_active() {
        let plan = plan_key_down("a", Some("a"), KeyModifiers::default(), true);
        let KeyDownPlan::SendKey(key) = plan else {
            panic!("expected key");
        };
        assert!(key.down);
        assert!(!key.emit_char);
        assert!(key.text.is_empty());

        // Repeat sets EVENTFLAG_IS_REPEAT and still suppresses CHAR to avoid doubling.
        let repeat_plan = plan_key_down(
            "a",
            Some("a"),
            KeyModifiers {
                repeat: true,
                ..Default::default()
            },
            true,
        );
        let KeyDownPlan::SendKey(rep) = repeat_plan else {
            panic!("expected repeat key");
        };
        assert!(rep.repeat);
        assert_ne!(rep.modifiers & event_flags::IS_REPEAT, 0);
        assert!(!rep.emit_char);

        // AltGr (ISO_Level3_Shift) arrives without alt/control and uses text handler once.
        let altgr = plan_key_down("EuroSign", Some("€"), KeyModifiers::default(), true);
        let KeyDownPlan::SendKey(altgr_key) = altgr else {
            panic!("expected altgr key");
        };
        assert!(!altgr_key.emit_char);

        // Emulated Ctrl+Alt AltGr sets ALTGR_DOWN and synthesizes once since GPUI skips text handler.
        let win_altgr = plan_key_down(
            "e",
            Some("€"),
            KeyModifiers {
                control: true,
                alt: true,
                ..Default::default()
            },
            true,
        );
        let KeyDownPlan::SendKey(win_key) = win_altgr else {
            panic!("expected emulated altgr key");
        };
        assert!(win_key.emit_char);
        assert_eq!(win_key.text, "€");
        assert_ne!(win_key.modifiers & event_flags::ALTGR_DOWN, 0);

        // Enter has no key_char and still synthesizes '\r'.
        let enter = plan_key_down("enter", None, KeyModifiers::default(), true);
        let KeyDownPlan::SendKey(enter_key) = enter else {
            panic!("expected enter key");
        };
        assert!(enter_key.emit_char);
        assert_eq!(enter_key.text, "\r");
    }

    #[test]
    fn browser_shortcuts_reserved_and_ctrl_space_left_alone() {
        let ctrl = KeyModifiers {
            control: true,
            ..Default::default()
        };
        let alt = KeyModifiers {
            alt: true,
            ..Default::default()
        };
        for key in ["k", "b", "=", "+", "-", "0"] {
            assert!(is_reserved_browser_shortcut(key, ctrl));
        }
        let shifted = KeyModifiers {
            shift: true,
            ..ctrl
        };
        for key in ["i", "d"] {
            assert!(is_reserved_browser_shortcut(key, shifted));
            assert!(!is_reserved_browser_shortcut(key, ctrl));
        }
        assert!(is_reserved_browser_shortcut("f11", KeyModifiers::default()));
        assert!(is_reserved_browser_shortcut("l", ctrl));
        assert!(is_reserved_browser_shortcut("r", ctrl));
        assert!(is_reserved_browser_shortcut("w", ctrl));
        assert!(is_reserved_browser_shortcut("q", ctrl));
        assert!(is_reserved_browser_shortcut("left", alt));
        assert!(is_reserved_browser_shortcut("right", alt));
        assert!(is_reserved_browser_shortcut("f5", KeyModifiers::default()));

        // Ctrl+Space must NEVER be reserved by the browser.
        assert!(!is_reserved_browser_shortcut("space", ctrl));
        let plan = plan_key_down("space", Some(" "), ctrl, true);
        let KeyDownPlan::SendKey(key) = plan else {
            panic!("Ctrl+Space must pass through");
        };
        assert_eq!(key.key, "space");
        assert!(!key.emit_char);
        assert_ne!(key.modifiers & event_flags::CONTROL_DOWN, 0);
    }

    #[test]
    fn focus_controller_suspends_and_validates_restoration() {
        let mut fc = FocusController::new(true);
        let t = fc.on_document_committed(1, false);
        assert!(!t.page_input_enabled);

        let t = fc.focus_page(1);
        assert_eq!(t.owner, FocusOwner::Page);
        assert_eq!(t.cef_focus, Some(true));
        assert!(t.page_input_enabled);

        // Opening address editor mid-composition suspends page input and finishes composition.
        let t = fc.focus_address(true);
        assert_eq!(t.owner, FocusOwner::Address);
        assert_eq!(t.cef_focus, Some(false));
        assert_eq!(t.composition, CompositionBoundary::Finish);
        assert!(!t.page_input_enabled);

        // Same document still valid -> restores Page focus.
        let t = fc.restore_from_chrome(FocusOwner::Address);
        assert_eq!(t.owner, FocusOwner::Page);
        assert_eq!(t.cef_focus, Some(true));
        assert!(t.restored_web_target);

        // Opening overlay on popup, then navigating to document 2 invalidates restoration.
        let _ = fc.focus_popup(1, true);
        let t = fc.open_overlay(true);
        assert_eq!(t.owner, FocusOwner::Overlay);
        assert_eq!(t.cef_focus, Some(false));
        assert_eq!(t.composition, CompositionBoundary::Finish);

        let _ = fc.on_document_committed(2, false);
        let t = fc.restore_from_chrome(FocusOwner::Overlay);
        assert_eq!(t.owner, FocusOwner::None);
        assert!(!t.restored_web_target);
        assert!(!t.page_input_enabled);
    }

    #[test]
    fn ime_state_handles_preedit_cancel_commit_and_measured_bounds() {
        let mut ime = PageImeState::default();
        ime.on_document_changed(1);

        // Preedit Japanese text with cursor at end.
        let cmd = ime.replace_and_mark_text(None, "にほん", Some(Utf16Range::collapsed(3)));
        assert!(matches!(cmd, ImeCommand::SetComposition { .. }));
        assert_eq!(ime.marked_text_range(), Some(Utf16Range::new(0, 3)));
        assert_eq!(
            ime.selected_text_range(),
            Some((Utf16Range::collapsed(3), false))
        );

        // CEF reports character bounds in view coordinates.
        assert!(ime.on_composition_range_changed(
            1,
            CompositionRangeSnapshot {
                range: Utf16Range::new(0, 3),
                character_bounds: vec![
                    ViewRect {
                        x: 20,
                        y: 40,
                        width: 14,
                        height: 20,
                    },
                    ViewRect {
                        x: 34,
                        y: 40,
                        width: 14,
                        height: 20,
                    },
                    ViewRect {
                        x: 48,
                        y: 40,
                        width: 14,
                        height: 20,
                    },
                ],
            }
        ));

        // Measured page bounds with sidebar rail (x=180) and top bar (y=48).
        let page = PageRect::new(180.0, 48.0, 780.0, 592.0);
        let b0 = ime
            .bounds_for_range(Utf16Range::collapsed(0), page)
            .unwrap();
        assert_eq!(b0, PageRect::new(200.0, 88.0, 14.0, 20.0));
        let bend = ime
            .bounds_for_range(Utf16Range::collapsed(3), page)
            .unwrap();
        assert_eq!(bend, PageRect::new(242.0, 88.0, 1.0, 20.0));
        assert_eq!(ime.character_index_for_point(218.0, 95.0, page), Some(1));

        // Wayland cancels composition via replace_text_in_range(Some(marked), "").
        let cancel = ime.replace_text(Some(Utf16Range::new(0, 3)), "");
        assert_eq!(cancel, ImeCommand::CancelComposition);
        assert_eq!(ime.marked_text_range(), None);

        // Compose again and commit emoji (UTF-16 length 2).
        let _ = ime.replace_and_mark_text(None, "かに", None);
        let commit = ime.replace_text(None, "🦀");
        assert!(matches!(commit, ImeCommand::CommitText { .. }));
        assert_eq!(ime.marked_text_range(), None);
        assert_eq!(
            ime.selected_text_range(),
            Some((Utf16Range::collapsed(2), false))
        );

        // Stale document updates are ignored.
        assert!(!ime.on_selection_changed(
            99,
            SelectionSnapshot {
                range: Some(Utf16Range::new(0, 5)),
                selected_text: Some("stale".into()),
                password_masked: false,
            }
        ));
    }

    #[test]
    fn debug_formatting_never_leaks_composed_or_clipboard_text() {
        let secret = "top-secret-clipboard-日本語";
        let ime_dbg = format!(
            "{:?}",
            ImeCommand::CommitText {
                text: secret.into(),
                replacement_range: None,
                relative_cursor_pos: 0,
            }
        );
        let edit_dbg = format!(
            "{:?}",
            EditCommand::Paste {
                text: secret.into(),
                plain_text: true,
            }
        );
        let key_dbg = format!(
            "{:?}",
            KeyInput {
                down: true,
                repeat: false,
                key: "a".into(),
                text: secret.into(),
                modifiers: 0,
                emit_char: false,
                native_key_code: 0,
            }
        );
        let sel_dbg = format!(
            "{:?}",
            SelectionSnapshot {
                range: Some(Utf16Range::new(0, 5)),
                selected_text: Some(secret.into()),
                password_masked: false,
            }
        );
        for out in [ime_dbg, edit_dbg, key_dbg, sel_dbg] {
            assert!(
                !out.contains(secret),
                "leaked secret in Debug output: {out}"
            );
        }
    }
}

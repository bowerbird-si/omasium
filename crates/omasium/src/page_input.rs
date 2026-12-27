//! GPUI `EntityInputHandler`, explicit focus ownership, keyboard/text routing,
//! clipboard and drag-and-drop bridge for the embedded web page.
//!
//! The same measured page bounds drive text input, pointer routing and popup placement.
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, Entity, EntityInputHandler,
    FocusHandle, KeyBinding, KeyDownEvent, KeyUpEvent, Modifiers, Pixels, Point, TextInputAction,
    TextInputConfiguration, UTF16Selection, Window, actions, point, px, size,
};
use omasium::text_input::{
    CompositionBoundary, CompositionRangeSnapshot, EditCommand, FocusController, FocusOwner,
    FocusTransition, KeyDownPlan, KeyModifiers, PageImeState, PageRect, SelectionSnapshot,
    TextDrag, TextInputModeState, Utf16Range, event_flags, is_reserved_browser_shortcut,
    plan_key_down_with_code, plan_key_up_with_code, text_fits_message, window_point_to_view,
};
use omasium::{Control, Input};

pub const PAGE_KEY_CONTEXT: &str = "WebPage";

actions!(
    omasium_page,
    [
        PageCopy,
        PageCut,
        PagePaste,
        PagePastePlain,
        PageSelectAll,
        PageUndo,
        PageRedo
    ]
);

/// Bind page-scoped clipboard and editing shortcuts.
///
/// Direct browser shortcuts (`Ctrl+L`, `Ctrl+R`, `Alt+Left`, `Alt+Right`,
/// `Ctrl+Q`, `Ctrl+W`, `F5`) stay in the shell. `Ctrl+Space` is deliberately
/// left unbound for the Wayland input method or active web page.
pub fn bind_page_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-c", PageCopy, Some(PAGE_KEY_CONTEXT)),
        KeyBinding::new("copy", PageCopy, Some(PAGE_KEY_CONTEXT)),
        KeyBinding::new("ctrl-x", PageCut, Some(PAGE_KEY_CONTEXT)),
        KeyBinding::new("cut", PageCut, Some(PAGE_KEY_CONTEXT)),
        KeyBinding::new("ctrl-v", PagePaste, Some(PAGE_KEY_CONTEXT)),
        KeyBinding::new("paste", PagePaste, Some(PAGE_KEY_CONTEXT)),
        KeyBinding::new("ctrl-shift-v", PagePastePlain, Some(PAGE_KEY_CONTEXT)),
        KeyBinding::new("ctrl-a", PageSelectAll, Some(PAGE_KEY_CONTEXT)),
        KeyBinding::new("ctrl-z", PageUndo, Some(PAGE_KEY_CONTEXT)),
        KeyBinding::new("ctrl-shift-z", PageRedo, Some(PAGE_KEY_CONTEXT)),
        KeyBinding::new("ctrl-y", PageRedo, Some(PAGE_KEY_CONTEXT)),
    ]);
}

pub type CommandSink = Rc<dyn Fn(Control)>;

pub fn bounds_to_page_rect(bounds: Bounds<Pixels>) -> PageRect {
    PageRect::new(
        f32::from(bounds.origin.x),
        f32::from(bounds.origin.y),
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
    )
}

pub fn page_rect_to_bounds(rect: PageRect) -> Bounds<Pixels> {
    Bounds::new(
        point(px(rect.x), px(rect.y)),
        size(px(rect.width), px(rect.height)),
    )
}

pub fn gpui_modifiers(modifiers: Modifiers, repeat: bool) -> KeyModifiers {
    KeyModifiers {
        shift: modifiers.shift,
        control: modifiers.control,
        alt: modifiers.alt,
        platform: modifiers.platform,
        altgr: false,
        capslock: false,
        repeat,
    }
}

fn gpui_keystroke_modifiers(keystroke: &gpui::Keystroke, repeat: bool) -> KeyModifiers {
    let mut mods = gpui_modifiers(keystroke.modifiers, repeat);
    // Preserve Shift on shifted punctuation (`!`, `@`, `/`, `?`, `_`, etc.) that
    // `Keystroke::from_rune` folds into `keystroke.shifted` for shortcut matching.
    if keystroke.shifted {
        mods.shift = true;
    }
    mods
}

pub fn gpui_pointer_modifiers(modifiers: Modifiers, pressed: bool) -> u32 {
    gpui_modifiers(modifiers, false).to_cef_flags()
        | if pressed {
            event_flags::LEFT_MOUSE_BUTTON
        } else {
            0
        }
}

/// Register the page's `EntityInputHandler` during paint using the measured
/// `page_bounds` (provided by layout / Phase 2.2 geometry snapshot).
pub fn register_input_handler(
    page_input: &Entity<PageInput>,
    page_bounds: Bounds<Pixels>,
    layout_revision: u64,
    window: &mut Window,
    cx: &mut App,
) {
    let (focus, ready) = page_input.update(cx, |state, _| {
        state.set_page_bounds(page_bounds);
        state.layout_revision = layout_revision;
        (state.focus_handle(), state.is_ready())
    });
    if ready {
        window.handle_input(
            &focus,
            ElementInputHandler::new(page_bounds, page_input.clone()),
            cx,
        );
    }
}

/// GPUI entity owning web page focus, IME composition state, keyboard routing,
/// and clipboard actions.
pub struct PageInput {
    focus: FocusHandle,
    focus_controller: FocusController,
    ime: PageImeState,
    page_bounds: Bounds<Pixels>,
    layout_revision: u64,
    ready: bool,
    last_modifiers: Modifiers,
    sink: Option<CommandSink>,
}

impl PageInput {
    pub fn new(window_active: bool, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            focus_controller: FocusController::new(window_active),
            ime: PageImeState::default(),
            page_bounds: Bounds::default(),
            layout_revision: 0,
            ready: false,
            last_modifiers: Modifiers::default(),
            sink: None,
        }
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    #[allow(dead_code)]
    pub fn focus_owner(&self) -> FocusOwner {
        self.focus_controller.owner()
    }

    pub fn page_input_enabled(&self) -> bool {
        self.ready && self.focus_controller.page_input_enabled()
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    #[allow(dead_code)]
    pub fn is_composing(&self) -> bool {
        self.ime.is_composing()
    }

    pub fn set_page_bounds(&mut self, bounds: Bounds<Pixels>) {
        self.page_bounds = bounds;
    }

    #[allow(dead_code)]
    pub fn page_bounds(&self) -> Bounds<Pixels> {
        self.page_bounds
    }

    pub fn view_point(&self, pos: Point<Pixels>) -> (i32, i32) {
        window_point_to_view(
            f32::from(pos.x),
            f32::from(pos.y),
            bounds_to_page_rect(self.page_bounds),
        )
    }

    pub fn attach_sink(&mut self, sink: CommandSink) {
        self.sink = Some(sink);
    }

    pub fn detach_sink(&mut self) {
        let transition = self
            .focus_controller
            .on_document_invalidated(self.ime.is_composing());
        self.apply_transition(transition);
        self.ime.on_document_changed(0);
        self.ready = false;
        self.last_modifiers = Modifiers::default();
        self.sink = None;
    }

    pub fn set_ready(&mut self, ready: bool) {
        self.ready = ready;
    }

    fn emit(&self, command: Control) {
        if let Some(sink) = &self.sink {
            sink(command);
        }
    }

    fn emit_page_input(&self, input: Input) {
        let document = self.ime.document();
        if document > 0 && self.ready && self.focus_controller.page_input_enabled() {
            self.emit(Control::Input {
                document,
                layout_revision: self.layout_revision,
                input,
            });
        }
    }

    fn apply_transition(&mut self, transition: FocusTransition) {
        let document = self.ime.document();
        match transition.composition {
            CompositionBoundary::None => {}
            CompositionBoundary::Finish => {
                if let Some(cmd) = self.ime.unmark_text()
                    && document > 0
                {
                    self.emit(Control::Input {
                        document,
                        layout_revision: self.layout_revision,
                        input: Input::Ime(cmd),
                    });
                }
            }
            CompositionBoundary::Cancel => {
                if let Some(cmd) = self.ime.cancel_composition()
                    && document > 0
                {
                    self.emit(Control::Input {
                        document,
                        layout_revision: self.layout_revision,
                        input: Input::Ime(cmd),
                    });
                }
            }
        }
        if let Some(focused) = transition.cef_focus {
            self.emit(Control::Focus(focused));
        }
    }

    /// Explicitly move focus to the web page surface.
    pub fn focus_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        let transition = self.focus_controller.focus_page(self.ime.document());
        self.apply_transition(transition);
        cx.notify();
    }

    /// Explicitly move focus to a CEF popup widget.
    pub fn focus_popup(&mut self, popup_open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        let transition = self
            .focus_controller
            .focus_popup(self.ime.document(), popup_open);
        self.apply_transition(transition);
        cx.notify();
    }

    /// Suspend page input when the address editor gains focus.
    pub fn suspend_for_address(&mut self, cx: &mut Context<Self>) {
        let transition = self.focus_controller.focus_address(self.ime.is_composing());
        self.apply_transition(transition);
        cx.notify();
    }

    /// Restore web focus after leaving the address editor if the previous
    /// document and target remain valid.
    pub fn resume_from_address(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let transition = self
            .focus_controller
            .restore_from_chrome(FocusOwner::Address);
        self.apply_transition(transition);
        if transition.restored_web_target {
            self.focus.focus(window, cx);
        }
        cx.notify();
        transition.restored_web_target
    }

    /// Suspend page input while a browser overlay is open.
    pub fn suspend_for_overlay(&mut self, cx: &mut Context<Self>) {
        let transition = self.focus_controller.open_overlay(self.ime.is_composing());
        self.apply_transition(transition);
        cx.notify();
    }

    /// Restore focus only if the prior
    /// document and target are still valid.
    pub fn resume_from_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let transition = self
            .focus_controller
            .restore_from_chrome(FocusOwner::Overlay);
        self.apply_transition(transition);
        if transition.restored_web_target {
            self.focus.focus(window, cx);
        }
        cx.notify();
        transition.restored_web_target
    }

    /// Track the CEF popup as part of the current document.
    pub fn set_popup_open(&mut self, open: bool, cx: &mut Context<Self>) {
        let transition = self
            .focus_controller
            .set_popup_open(open, self.ime.is_composing());
        self.apply_transition(transition);
        cx.notify();
    }

    pub fn set_window_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if !active {
            self.last_modifiers = Modifiers::default();
        }
        let transition = self
            .focus_controller
            .set_window_active(active, self.ime.is_composing());
        self.apply_transition(transition);
        cx.notify();
    }

    pub fn on_document_committed(
        &mut self,
        document: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let transition = self
            .focus_controller
            .on_document_committed(document, self.ime.is_composing());
        self.apply_transition(transition);
        self.ime.on_document_changed(document);
        self.ready = false;
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    pub fn on_document_invalidated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let transition = self
            .focus_controller
            .on_document_invalidated(self.ime.is_composing());
        self.apply_transition(transition);
        self.ime.on_document_changed(0);
        self.ready = false;
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    pub fn on_selection_changed(
        &mut self,
        document: u64,
        snapshot: SelectionSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ime.on_selection_changed(document, snapshot) {
            window.notify_text_selection_changed(&self.focus);
            cx.notify();
        }
    }

    pub fn on_composition_range_changed(
        &mut self,
        document: u64,
        snapshot: CompositionRangeSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ime.on_composition_range_changed(document, snapshot) {
            window.notify_text_selection_changed(&self.focus);
            cx.notify();
        }
    }

    pub fn on_text_input_mode_changed(
        &mut self,
        document: u64,
        mode: TextInputModeState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ime.on_text_input_mode_changed(document, mode) {
            window.notify_text_input_changed(&self.focus);
            cx.notify();
        }
    }

    /// Synchronize text copied or cut from CEF into GPUI's clipboard without
    /// ever logging clipboard contents or leaking password-masked selections.
    pub fn on_clipboard_text(&self, document: u64, text: String, cx: &mut Context<Self>) {
        if !self.page_input_enabled()
            || document != self.ime.document()
            || text.is_empty()
            || self.ime.is_password_masked()
        {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    pub fn pass_shortcut(&mut self, key: &gpui::Keystroke, window: &Window) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        let mods = gpui_keystroke_modifiers(key, false);
        let native_code = key.physical_key.unwrap_or(0) as i32;
        let mut down = plan_key_up_with_code(&key.key, mods, native_code);
        down.down = true;
        self.emit_page_input(Input::Key(down));
        // Normal key-up handling suppresses browser-reserved keys.
        if is_reserved_browser_shortcut(&key.key, mods) {
            self.emit_page_input(Input::Key(plan_key_up_with_code(
                &key.key,
                mods,
                native_code,
            )));
        }
    }

    pub fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        if event.keystroke.key == "escape"
            && let Some(cmd) = self.ime.cancel_composition()
        {
            self.emit_page_input(Input::Ime(cmd));
            window.notify_text_input_changed(&self.focus);
            cx.notify();
        }
        let mods = gpui_keystroke_modifiers(&event.keystroke, event.is_held);
        match event.keystroke.key.as_str() {
            "shift" => self.last_modifiers.shift = true,
            "control" => self.last_modifiers.control = true,
            "alt" => self.last_modifiers.alt = true,
            "meta" => self.last_modifiers.platform = true,
            _ => {}
        }
        let native_code = event.keystroke.physical_key.unwrap_or(0) as i32;
        // Only suppress synthetic CHAR when the focused page element is editable (IME will
        // insert text via `replace_text_in_range`). Non-editable surfaces (`<video>`, `<canvas>`,
        // HTML5 KVM consoles) need direct RAWKEYDOWN + CHAR delivery with physical key codes.
        let input_handler_active =
            self.ready && self.focus.is_focused(window) && self.ime.text_input_mode().is_editable();
        if let KeyDownPlan::SendKey(key) = plan_key_down_with_code(
            &event.keystroke.key,
            event.keystroke.key_char.as_deref(),
            mods,
            input_handler_active,
            native_code,
        ) {
            self.emit_page_input(Input::Key(key));
        }
    }

    pub fn handle_key_up(&mut self, event: &KeyUpEvent, window: &Window) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        let mods = gpui_keystroke_modifiers(&event.keystroke, false);
        match event.keystroke.key.as_str() {
            "shift" => self.last_modifiers.shift = false,
            "control" => self.last_modifiers.control = false,
            "alt" => self.last_modifiers.alt = false,
            "meta" => self.last_modifiers.platform = false,
            _ => {}
        }
        let native_code = event.keystroke.physical_key.unwrap_or(0) as i32;
        if !is_reserved_browser_shortcut(&event.keystroke.key, mods) {
            self.emit_page_input(Input::Key(plan_key_up_with_code(
                &event.keystroke.key,
                mods,
                native_code,
            )));
        }
    }

    /// Forward standalone modifier press/release transitions from Rune's `on_mods`
    /// to CEF with physical XKB keycodes (ShiftLeft=50, ControlLeft=37, AltLeft=64,
    /// SuperLeft=133) so HTML5 KVM consoles and web apps receive bare modifier keys.
    pub fn handle_modifiers_changed(&mut self, next: Modifiers, window: &Window) {
        let prev = self.last_modifiers;
        self.last_modifiers = next;
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        let cef_mods = gpui_modifiers(next, false);
        for (name, xkb, was, now) in [
            ("shift", 50, prev.shift, next.shift),
            ("control", 37, prev.control, next.control),
            ("alt", 64, prev.alt, next.alt),
            ("meta", 133, prev.platform, next.platform),
        ] {
            if !was && now {
                if let KeyDownPlan::SendKey(key) =
                    plan_key_down_with_code(name, None, cef_mods, false, xkb)
                {
                    self.emit_page_input(Input::Key(key));
                }
            } else if was && !now {
                self.emit_page_input(Input::Key(plan_key_up_with_code(name, cef_mods, xkb)));
            }
        }
    }

    pub fn handle_tab(&mut self, reverse: bool, window: &Window) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        let mods = KeyModifiers {
            shift: reverse,
            ..Default::default()
        };
        // Linux XKB Tab keycode = evdev 15 + 8 = 23.
        if let KeyDownPlan::SendKey(key) = plan_key_down_with_code("tab", None, mods, true, 23) {
            self.emit_page_input(Input::Key(key));
        }
    }

    pub fn copy(&mut self, window: &Window) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        self.emit_page_input(Input::Edit(EditCommand::Copy));
    }

    pub fn cut(&mut self, window: &Window) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        self.emit_page_input(Input::Edit(EditCommand::Cut));
    }

    pub fn paste_from_clipboard(
        &mut self,
        plain_text: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        self.paste_text(text, plain_text, window, cx);
    }

    pub fn paste_text(
        &mut self,
        text: String,
        plain_text: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() || text.is_empty() {
            return;
        }
        if !text_fits_message(&text) {
            eprintln!("omasium: paste exceeds the text transport limit");
            return;
        }
        let _ = self.ime.replace_text(None, &text);
        self.emit_page_input(Input::Edit(EditCommand::Paste { text, plain_text }));
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    pub fn select_all(&mut self, window: &Window) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        self.emit_page_input(Input::Edit(EditCommand::SelectAll));
    }

    pub fn undo(&mut self, window: &Window) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        self.emit_page_input(Input::Edit(EditCommand::Undo));
    }

    pub fn redo(&mut self, window: &Window) {
        if !self.focus.is_focused(window) || !self.page_input_enabled() {
            return;
        }
        self.emit_page_input(Input::Edit(EditCommand::Redo));
    }

    #[allow(dead_code)]
    pub fn drag_enter(&mut self, pos: Point<Pixels>, modifiers: Modifiers, text: String) {
        if !text_fits_message(&text) {
            return;
        }
        let (x, y) = self.view_point(pos);
        self.emit_page_input(Input::Drag(TextDrag::Enter {
            x,
            y,
            modifiers: gpui_pointer_modifiers(modifiers, true),
            text,
        }));
    }

    #[allow(dead_code)]
    pub fn drag_over(&mut self, pos: Point<Pixels>, modifiers: Modifiers) {
        let (x, y) = self.view_point(pos);
        self.emit_page_input(Input::Drag(TextDrag::Over {
            x,
            y,
            modifiers: gpui_pointer_modifiers(modifiers, true),
        }));
    }

    #[allow(dead_code)]
    pub fn drag_leave(&mut self) {
        self.emit_page_input(Input::Drag(TextDrag::Leave));
    }

    #[allow(dead_code)]
    pub fn drag_drop(&mut self, pos: Point<Pixels>, modifiers: Modifiers) {
        let (x, y) = self.view_point(pos);
        self.emit_page_input(Input::Drag(TextDrag::Drop {
            x,
            y,
            modifiers: gpui_pointer_modifiers(modifiers, false),
        }));
    }
}

impl EntityInputHandler for PageInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let (text, adjusted) = self.ime.text_for_range(Utf16Range::from_range(range))?;
        *adjusted_range = Some(adjusted.to_range());
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let (range, reversed) = self.ime.selected_text_range()?;
        Some(UTF16Selection {
            range: range.to_range(),
            reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.ime.marked_text_range().map(Utf16Range::to_range)
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cmd) = self.ime.unmark_text() {
            self.emit_page_input(Input::Ime(cmd));
            window.notify_text_input_changed(&self.focus);
            cx.notify();
        }
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste_text(text, false, window, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.page_input_enabled() || !text_fits_message(text) {
            return;
        }
        let cmd = self
            .ime
            .replace_text(range.map(Utf16Range::from_range), text);
        self.emit_page_input(Input::Ime(cmd));
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.page_input_enabled() || !text_fits_message(new_text) {
            return;
        }
        let cmd = self.ime.replace_and_mark_text(
            range.map(Utf16Range::from_range),
            new_text,
            new_selected_range.map(Utf16Range::from_range),
        );
        self.emit_page_input(Input::Ime(cmd));
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        self.page_bounds = element_bounds;
        self.ime
            .bounds_for_range(
                Utf16Range::from_range(range_utf16),
                bounds_to_page_rect(element_bounds),
            )
            .map(page_rect_to_bounds)
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.page_bounds = element_bounds;
        self.ime
            .selection_bounds_for_range(
                Utf16Range::from_range(range_utf16),
                bounds_to_page_rect(element_bounds),
            )
            .into_iter()
            .map(page_rect_to_bounds)
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.ime.character_index_for_point(
            f32::from(point.x),
            f32::from(point.y),
            bounds_to_page_rect(self.page_bounds),
        )
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        self.page_input_enabled() && self.ime.text_input_mode().is_editable()
    }

    fn text_input_configuration(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> TextInputConfiguration {
        let input_action = match self.ime.text_input_mode() {
            TextInputModeState::Search => TextInputAction::Search,
            TextInputModeState::Url => TextInputAction::Go,
            _ => TextInputAction::Unspecified,
        };
        TextInputConfiguration {
            input_action,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{AppContext as _, Keystroke, WindowOptions, div, prelude::*};
    use omasium::text_input::{ImeCommand, ViewRect};

    use super::*;

    struct HostView(Entity<PageInput>);

    impl Render for HostView {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let focus = self.0.read(cx).focus_handle();
            div().track_focus(&focus).size_full()
        }
    }

    #[test]
    fn gpui_entity_input_handler_focus_ime_bounds_and_clipboard_are_isolated() {
        let recorded: Rc<RefCell<Vec<Control>>> = Rc::new(RefCell::new(Vec::new()));
        let sink_log = recorded.clone();
        let ran = Rc::new(RefCell::new(false));
        let ran_flag = ran.clone();

        gpui_platform::headless().run(move |cx: &mut App| {
            bind_page_keys(cx);
            let opening = cx.open_window(WindowOptions::default(), move |_window, cx| {
                let page_input = cx.new(|cx| {
                    let mut input = PageInput::new(true, cx);
                    let log = sink_log.clone();
                    input.attach_sink(Rc::new(move |cmd| log.borrow_mut().push(cmd)));
                    input
                });
                cx.new(|_| HostView(page_input))
            });

            cx.spawn(async move |cx| {
                let window = opening.await.unwrap();
                cx.update(|cx| {
                    window
                        .update(cx, |host, window, cx| {
                            let page_input = host.0.clone();
                            let measured =
                                Bounds::new(point(px(160.), px(42.)), size(px(800.), px(598.)));

                            page_input.update(cx, |p, cx| {
                                p.set_page_bounds(measured);
                                p.on_document_committed(1, window, cx);
                                p.set_ready(true);
                                p.focus_page(window, cx);
                            });
                            assert_eq!(page_input.read(cx).focus_owner(), FocusOwner::Page);
                            assert!(page_input.read(cx).page_input_enabled());
                            assert_eq!(page_input.read(cx).page_bounds(), measured);

                            // Preedit -> bounds translation through measured page bounds -> Wayland cancel.
                            page_input.update(cx, |p, cx| {
                                p.replace_and_mark_text_in_range(
                                    None,
                                    "にほん",
                                    Some(3..3),
                                    window,
                                    cx,
                                );
                                assert!(p.is_composing());
                                assert_eq!(p.marked_text_range(window, cx), Some(0..3));
                                let mut adj = None;
                                assert_eq!(
                                    p.text_for_range(0..3, &mut adj, window, cx).as_deref(),
                                    Some("にほん")
                                );
                                p.on_composition_range_changed(
                                    1,
                                    CompositionRangeSnapshot {
                                        range: Utf16Range::new(0, 3),
                                        character_bounds: vec![
                                            ViewRect {
                                                x: 10,
                                                y: 20,
                                                width: 14,
                                                height: 18,
                                            },
                                            ViewRect {
                                                x: 24,
                                                y: 20,
                                                width: 14,
                                                height: 18,
                                            },
                                            ViewRect {
                                                x: 38,
                                                y: 20,
                                                width: 14,
                                                height: 18,
                                            },
                                        ],
                                    },
                                    window,
                                    cx,
                                );
                                let b = p.bounds_for_range(1..1, measured, window, cx).unwrap();
                                assert_eq!(b.origin, point(px(184.), px(62.)));
                                assert_eq!(
                                    p.character_index_for_point(
                                        point(px(188.), px(66.)),
                                        window,
                                        cx
                                    ),
                                    Some(1)
                                );
                                // Wayland cancel pattern: replace marked range with empty string.
                                p.replace_text_in_range(Some(0..3), "", window, cx);
                                assert!(!p.is_composing());
                            });

                            // Isolated paste via EntityInputHandler::paste (no desktop clipboard).
                            page_input.update(cx, |p, cx| {
                                p.paste(
                                    ClipboardItem::new_string("pasted-text".into()),
                                    window,
                                    cx,
                                );
                            });

                            // Printable keydown suppresses CHAR; Ctrl+Space passes through cleanly.
                            page_input.update(cx, |p, cx| {
                                p.handle_key_down(
                                    &KeyDownEvent {
                                        keystroke: Keystroke {
                                            modifiers: Modifiers::default(),
                                            key: "a".into(),
                                            key_char: Some("a".into()),
                                            ..Default::default()
                                        },
                                        is_held: false,
                                        prefer_character_input: false,
                                    },
                                    window,
                                    cx,
                                );
                                p.handle_key_down(
                                    &KeyDownEvent {
                                        keystroke: Keystroke {
                                            modifiers: Modifiers::control(),
                                            key: "space".into(),
                                            key_char: Some(" ".into()),
                                            ..Default::default()
                                        },
                                        is_held: false,
                                        prefer_character_input: false,
                                    },
                                    window,
                                    cx,
                                );
                            });

                            // Suspend for overlay mid-composition, then invalidate on doc change.
                            page_input.update(cx, |p, cx| {
                                p.replace_and_mark_text_in_range(None, "かな", None, window, cx);
                                p.suspend_for_overlay(cx);
                                assert_eq!(p.focus_owner(), FocusOwner::Overlay);
                                assert!(!p.page_input_enabled());
                                assert!(!p.is_composing());
                                p.on_document_committed(2, window, cx);
                                assert!(!p.resume_from_overlay(window, cx));
                            });

                            *ran_flag.borrow_mut() = true;
                        })
                        .unwrap();
                    cx.quit();
                });
            })
            .detach();
        });

        assert!(*ran.borrow());
        let commands = recorded.borrow();
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input {document:1, input: Input::Ime(ImeCommand::SetComposition { text, .. }), ..} if text == "にほん"
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input {
                document: 1,
                input: Input::Ime(ImeCommand::CancelComposition),
                ..
            }
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input {document:1, input: Input::Edit(EditCommand::Paste { text, .. }), ..} if text == "pasted-text"
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input {document:1, input: Input::Key(k), ..} if k.key == "a" && !k.emit_char
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input {document:1, input: Input::Key(k), ..}
                if k.key == "space" && !k.emit_char && (k.modifiers & event_flags::CONTROL_DOWN) != 0
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input {
                document: 1,
                input: Input::Ime(ImeCommand::FinishComposition {
                    keep_selection: false
                }),
                ..
            }
        )));
    }

    #[test]
    fn non_editable_surface_forwards_physical_keycodes_and_chars_for_kvm() {
        let recorded: Rc<RefCell<Vec<Control>>> = Rc::new(RefCell::new(Vec::new()));
        let sink_log = recorded.clone();
        let ran = Rc::new(RefCell::new(false));
        let ran_flag = ran.clone();

        gpui_platform::headless().run(move |cx: &mut App| {
            bind_page_keys(cx);
            let opening = cx.open_window(WindowOptions::default(), move |_window, cx| {
                let page_input = cx.new(|cx| {
                    let mut input = PageInput::new(true, cx);
                    let log = sink_log.clone();
                    input.attach_sink(Rc::new(move |cmd| log.borrow_mut().push(cmd)));
                    input
                });
                cx.new(|_| HostView(page_input))
            });

            cx.spawn(async move |cx| {
                let window = opening.await.unwrap();
                cx.update(|cx| {
                    window
                        .update(cx, |host, window, cx| {
                            let page_input = host.0.clone();
                            page_input.update(cx, |p, cx| {
                                p.on_document_committed(1, window, cx);
                                p.set_ready(true);
                                p.focus_page(window, cx);
                                // Non-editable `<video>` / `<canvas>` HTML5 KVM surface.
                                p.on_text_input_mode_changed(
                                    1,
                                    TextInputModeState::None,
                                    window,
                                    cx,
                                );
                                assert!(!p.accepts_text_input(window, cx));

                                // Plain key with physical XKB keycode emits RAWKEYDOWN + CHAR.
                                p.handle_key_down(
                                    &KeyDownEvent {
                                        keystroke: Keystroke {
                                            modifiers: Modifiers::default(),
                                            key: "a".into(),
                                            key_char: Some("a".into()),
                                            shifted: false,
                                            physical_key: Some(38),
                                        },
                                        is_held: false,
                                        prefer_character_input: false,
                                    },
                                    window,
                                    cx,
                                );
                                // Shifted symbol keeps SHIFT_DOWN via `keystroke.shifted` + physical code.
                                p.handle_key_down(
                                    &KeyDownEvent {
                                        keystroke: Keystroke {
                                            modifiers: Modifiers::default(),
                                            key: "?".into(),
                                            key_char: Some("?".into()),
                                            shifted: true,
                                            physical_key: Some(61),
                                        },
                                        is_held: false,
                                        prefer_character_input: false,
                                    },
                                    window,
                                    cx,
                                );
                                // Standalone modifier press + release carries physical XKB code.
                                let shift_stroke = Keystroke {
                                    modifiers: Modifiers::shift(),
                                    key: "shift".into(),
                                    key_char: None,
                                    shifted: false,
                                    physical_key: Some(50),
                                };
                                p.handle_key_down(
                                    &KeyDownEvent {
                                        keystroke: shift_stroke.clone(),
                                        is_held: false,
                                        prefer_character_input: false,
                                    },
                                    window,
                                    cx,
                                );
                                p.handle_key_up(
                                    &KeyUpEvent {
                                        keystroke: shift_stroke,
                                    },
                                    window,
                                );

                                // Standalone modifier transitions via `on_mods` also emit Control down/up.
                                p.handle_modifiers_changed(Modifiers::control(), window);
                                p.handle_modifiers_changed(Modifiers::default(), window);

                                // Returning to an editable `<input>` re-enables IME and suppresses CHAR.
                                p.on_text_input_mode_changed(
                                    1,
                                    TextInputModeState::Text,
                                    window,
                                    cx,
                                );
                                assert!(p.accepts_text_input(window, cx));
                                p.handle_key_down(
                                    &KeyDownEvent {
                                        keystroke: Keystroke {
                                            modifiers: Modifiers::default(),
                                            key: "b".into(),
                                            key_char: Some("b".into()),
                                            shifted: false,
                                            physical_key: Some(56),
                                        },
                                        is_held: false,
                                        prefer_character_input: false,
                                    },
                                    window,
                                    cx,
                                );
                            });
                            *ran_flag.borrow_mut() = true;
                        })
                        .unwrap();
                    cx.quit();
                });
            })
            .detach();
        });

        assert!(*ran.borrow());
        let commands = recorded.borrow();
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input { document: 1, input: Input::Key(k), .. }
                if k.down && k.key == "a" && k.emit_char && k.text == "a" && k.native_key_code == 38
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input { document: 1, input: Input::Key(k), .. }
                if k.down
                    && k.key == "?"
                    && k.emit_char
                    && k.text == "?"
                    && k.native_key_code == 61
                    && (k.modifiers & event_flags::SHIFT_DOWN) != 0
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input { document: 1, input: Input::Key(k), .. }
                if k.down && k.key == "shift" && !k.emit_char && k.native_key_code == 50
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input { document: 1, input: Input::Key(k), .. }
                if !k.down && k.key == "shift" && k.native_key_code == 50
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input { document: 1, input: Input::Key(k), .. }
                if k.down && k.key == "control" && !k.emit_char && k.native_key_code == 37
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input { document: 1, input: Input::Key(k), .. }
                if !k.down && k.key == "control" && k.native_key_code == 37
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            Control::Input { document: 1, input: Input::Key(k), .. }
                if k.down && k.key == "b" && !k.emit_char && k.native_key_code == 56
        )));
    }
}

//! Text fields. The entity holds the value, placeholder and focus; Rune edits and draws the text.
use std::rc::Rc;

use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, RenderOnce, Role,
    SharedString, Subscription, TextField, Window,
};

use crate::Theme;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Change,
    PressEnter { secondary: bool, shift: bool },
    Focus,
    Blur,
}

#[derive(Clone, Default)]
pub struct InputAccessibility {
    label: Option<SharedString>,
}
impl InputAccessibility {
    /// Every field is a text field to Rune, so the role adds nothing.
    pub fn new(_: Option<Role>) -> Self {
        Self::default()
    }
    pub fn with_label(mut self, label: Option<SharedString>) -> Self {
        self.label = label;
        self
    }
}

/// The state of an [`Input`], or of a [`Textarea`] when it has `LINES`.
pub struct FieldState<const LINES: bool> {
    focus: FocusHandle,
    text: SharedString,
    /// Counts the changes that didn't come from typing.
    revision: u64,
    select_all: bool,
    placeholder: SharedString,
    accessibility: InputAccessibility,
    _focus: [Subscription; 2],
}
pub type InputState = FieldState<false>;
pub type TextareaState = FieldState<true>;
impl<const LINES: bool> EventEmitter<InputEvent> for FieldState<LINES> {}
impl<const LINES: bool> FieldState<LINES> {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle().for_text().tab_stop(true);
        Self {
            _focus: [
                cx.on_focus(&focus, window, |_, _, cx| cx.emit(InputEvent::Focus)),
                cx.on_blur(&focus, window, |_, _, cx| cx.emit(InputEvent::Blur)),
            ],
            focus,
            text: SharedString::default(),
            revision: 0,
            select_all: false,
            placeholder: SharedString::default(),
            accessibility: InputAccessibility::default(),
        }
    }
    pub fn default_value(mut self, value: impl Into<SharedString>) -> Self {
        self.text = value.into();
        self
    }
    pub fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = placeholder.into();
        self
    }
    /// Lines always wrap.
    pub fn soft_wrap(self, _: bool) -> Self {
        self
    }
    /// The field is as tall as what holds it.
    pub fn auto_grow(self, _: usize, _: usize) -> Self {
        self
    }
    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = placeholder.into();
        if self.placeholder != placeholder {
            self.placeholder = placeholder;
            cx.notify();
        }
    }
    pub fn set_accessibility(&mut self, accessibility: InputAccessibility) {
        self.accessibility = accessibility;
    }
    pub fn value(&self) -> SharedString {
        self.text.clone()
    }
    /// Replaces the text without an [`InputEvent::Change`].
    pub fn set_value(
        &mut self,
        value: impl Into<SharedString>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.text = value.into();
        self.select_all = false;
        self.revision += 1;
        cx.notify();
    }
    pub fn select_all(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.select_all = true;
        self.revision += 1;
        cx.notify();
    }
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
    }
}
impl<const LINES: bool> Focusable for FieldState<LINES> {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn field<const LINES: bool>(state: &Entity<FieldState<LINES>>, cx: &App) -> TextField {
    let colors = &Theme::global(cx).tokens.colors;
    let now = state.read(cx);
    let (typed, enter) = (state.clone(), state.clone());
    TextField {
        entity: state.entity_id(),
        focus: now.focus.clone(),
        text: now.text.to_string(),
        revision: now.revision,
        select_all: now.select_all,
        placeholder: now.placeholder.clone(),
        multiline: LINES,
        label: now.accessibility.label.clone(),
        placeholder_color: colors.muted_foreground,
        caret_color: colors.foreground,
        on_text: Rc::new(move |text, _, cx| {
            typed.update(cx, |state, cx| {
                if *state.text != *text {
                    state.text = text.into();
                    cx.emit(InputEvent::Change);
                    cx.notify();
                }
            });
        }),
        on_enter: Rc::new(move |window, cx| {
            let mods = window.modifiers();
            enter.update(cx, |_, cx| {
                cx.emit(InputEvent::PressEnter {
                    secondary: mods.control,
                    shift: mods.shift,
                });
            });
        }),
    }
}

#[derive(IntoElement)]
pub struct Input {
    state: Entity<InputState>,
}
impl Input {
    pub fn new(state: &Entity<InputState>) -> Self {
        Self {
            state: state.clone(),
        }
    }
}
impl RenderOnce for Input {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        field(&self.state, cx)
    }
}

#[derive(IntoElement)]
pub struct Textarea {
    state: Entity<TextareaState>,
}
impl Textarea {
    pub fn new(state: &Entity<TextareaState>) -> Self {
        Self {
            state: state.clone(),
        }
    }
}
impl RenderOnce for Textarea {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        field(&self.state, cx)
    }
}

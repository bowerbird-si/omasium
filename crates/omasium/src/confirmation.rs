//! Shared keyboard-accessible confirmations with a scrollable preview.
use super::*;
use gpui::{EventEmitter, PromptButton, PromptResponse};

struct Confirmation {
    message: String,
    details: String,
    buttons: Vec<PromptButton>,
    selected: usize,
    cancel: usize,
    focus: FocusHandle,
}

pub(crate) fn install(cx: &mut App) {
    cx.set_prompt_builder(|_, message, detail, buttons, handle, window, cx| {
        let cancel = buttons
            .iter()
            .position(PromptButton::is_cancel)
            .unwrap_or_default();
        let view = cx.new(|cx| Confirmation {
            message: message.to_owned(),
            details: detail.unwrap_or_default().into(),
            buttons: buttons.to_vec(),
            selected: cancel,
            cancel,
            focus: cx.focus_handle(),
        });
        handle.with_view(view, window, cx)
    });
}

impl Focusable for Confirmation {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl EventEmitter<PromptResponse> for Confirmation {}

impl Render for Confirmation {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.global::<Theme>().clone();
        let size = window.viewport_size();
        let actions = self.buttons.iter().enumerate().map(|(i, button)| {
            let selected = self.selected == i;
            let hover = t.hover_fill();
            div()
                .id(("confirm", i))
                .role(Role::Button)
                .aria_label(button.label().clone())
                .cursor_pointer()
                .border_1()
                .border_color(rgb(if selected { t.accent } else { t.hairline }))
                .bg(rgb(if selected { t.field } else { t.background }))
                .hover(move |s| s.bg(rgb(hover)))
                .rounded(px(5.))
                .px(px(12.))
                .py(px(6.))
                .child(button.label().clone())
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    cx.emit(PromptResponse(i));
                }))
        });
        div()
            .absolute()
            .inset_0()
            .bg(gpui::rgba(0x00000088))
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("browser-confirmation")
                    .track_focus(&self.focus)
                    .role(Role::Dialog)
                    .aria_label(self.message.clone())
                    .on_action(cx.listener(|this, _: &Cancel, _, cx| {
                        cx.stop_propagation();
                        cx.emit(PromptResponse(this.cancel));
                    }))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        let k = &event.keystroke;
                        let count = this.buttons.len();
                        if count == 0 {
                            return;
                        }
                        match k.key.as_str() {
                            "escape" => cx.emit(PromptResponse(this.cancel)),
                            "enter" | "space" => cx.emit(PromptResponse(this.selected)),
                            "left" | "up" => this.selected = (this.selected + count - 1) % count,
                            "tab" if k.modifiers.shift => {
                                this.selected = (this.selected + count - 1) % count
                            }
                            "tab" | "right" | "down" => this.selected = (this.selected + 1) % count,
                            _ => return,
                        }
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .w(px((f32::from(size.width) - 32.).clamp(200., 500.)))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .p(px(18.))
                    .rounded(px(10.))
                    .bg(rgb(t.background))
                    .border_1()
                    .border_color(rgb(t.hairline))
                    .font_family(t.font_sans.clone())
                    .text_color(rgb(t.foreground))
                    .text_size(px(t.text_ui()))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(t.text_title()))
                            .child(self.message.clone()),
                    )
                    .child(
                        div()
                            .id("confirmation-details")
                            .w_full()
                            .max_h(px(f32::from(size.height) * 0.45))
                            .overflow_y_scroll()
                            .child(self.details.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .gap(px(8.))
                            .children(actions),
                    ),
            )
    }
}

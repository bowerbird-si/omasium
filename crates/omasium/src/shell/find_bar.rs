//! Floating Find-in-Page bar (`Ctrl+F`, `Enter` / `Shift+Enter`, `F3` / `Shift+F3`, `Esc`).
//!
//! Drives live CEF `CefBrowserHost::Find` + `OnFindResult` on web pages AND
//! provides instant case-sensitive/insensitive match counting on native GPUI Reader Mode.

use gpui::{
    Context, Entity, FontWeight, KeyDownEvent, MouseButton, Role, div, prelude::*, px, rgb,
};
use gpui_base::input::{Input as FindInput, InputState};

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg, keybind_tooltip};

/// Live Find-in-Page state for the active tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FindBarState {
    pub open: bool,
    pub query: String,
    pub match_case: bool,
    pub active_match: usize,
    pub total_matches: usize,
    pub has_result: bool,
}

impl FindBarState {
    pub fn reset_results(&mut self) {
        self.active_match = 0;
        self.total_matches = 0;
        self.has_result = false;
    }

    #[must_use]
    pub fn counter_label(&self) -> Option<(String, bool)> {
        if self.query.is_empty() {
            return None;
        }
        if !self.has_result {
            return Some(("…".to_owned(), false));
        }
        if self.total_matches == 0 {
            Some(("0 / 0".to_owned(), true))
        } else {
            let ordinal = self.active_match.clamp(1, self.total_matches);
            Some((format!("{ordinal} / {}", self.total_matches), false))
        }
    }
}

/// Count non-overlapping occurrences of `query` inside `text` (used for Reader Mode find).
#[must_use]
pub fn count_text_matches(text: &str, query: &str, match_case: bool) -> usize {
    if query.is_empty() {
        return 0;
    }
    if match_case {
        text.match_indices(query).count()
    } else {
        let hay = text.to_lowercase();
        let needle = query.to_lowercase();
        if needle.is_empty() {
            0
        } else {
            hay.match_indices(&needle).count()
        }
    }
}

/// Render the floating top-right Find-in-Page bar inside the page viewport.
pub fn render_find_bar(
    state: &FindBarState,
    input: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let hover_bg = theme.hover_fill();
    let match_case = state.match_case;
    let counter = state.counter_label();
    let has_matches = state.total_matches > 0;

    div()
        .id("find-in-page-bar")
        .role(Role::Search)
        .aria_label("Find in page")
        .absolute()
        .top(px(10.))
        .right(px(14.))
        .w(px(344.))
        .h(px(36.))
        .px(px(8.))
        .rounded(px(8.))
        .bg(rgb(theme.field))
        .border_1()
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
        .flex()
        .items_center()
        .gap(px(5.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            let key = event.keystroke.key.as_str();
            let shift = event.keystroke.modifiers.shift;
            if key == "enter" {
                cx.stop_propagation();
                this.step_find_in_page(!shift, cx);
            } else if key == "escape" {
                cx.stop_propagation();
                this.close_find_in_page(window, cx);
            }
        }))
        .child(icon_svg(Icon::Search, 13., theme.muted))
        .child(div().flex_1().min_w_0().child(FindInput::new(input)))
        .when_some(counter, |row, (label, is_zero)| {
            row.child(
                div()
                    .flex_none()
                    .font_family(theme.font_mono.clone())
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(if is_zero { theme.danger } else { theme.muted }))
                    .child(label),
            )
        })
        .child(div().w(px(1.)).h(px(14.)).bg(rgb(theme.hairline)))
        .child(
            div()
                .id("find-match-case")
                .role(Role::Button)
                .aria_label("Match case")
                .w(px(24.))
                .h(px(24.))
                .rounded(px(4.))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .when(match_case, |el| {
                    el.bg(rgb(theme.wash))
                        .border_1()
                        .border_color(rgb(theme.accent))
                })
                .hover(move |s| s.bg(rgb(hover_bg)))
                .tooltip(keybind_tooltip("Match case", None, theme))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_find_match_case(cx);
                }))
                .child(
                    div()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if match_case {
                            theme.accent
                        } else {
                            theme.muted
                        }))
                        .child("Aa"),
                ),
        )
        .child(
            div()
                .id("find-prev")
                .role(Role::Button)
                .aria_label("Previous match")
                .w(px(22.))
                .h(px(24.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .when(has_matches, |el| {
                    el.cursor_pointer().hover(move |s| s.bg(rgb(hover_bg)))
                })
                .tooltip(keybind_tooltip(
                    "Previous match",
                    Some("Shift Enter"),
                    theme,
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.step_find_in_page(false, cx);
                }))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(if has_matches {
                            theme.foreground
                        } else {
                            theme.muted
                        }))
                        .child("↑"),
                ),
        )
        .child(
            div()
                .id("find-next")
                .role(Role::Button)
                .aria_label("Next match")
                .w(px(22.))
                .h(px(24.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .when(has_matches, |el| {
                    el.cursor_pointer().hover(move |s| s.bg(rgb(hover_bg)))
                })
                .tooltip(keybind_tooltip("Next match", Some("Enter"), theme))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.step_find_in_page(true, cx);
                }))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(if has_matches {
                            theme.foreground
                        } else {
                            theme.muted
                        }))
                        .child("↓"),
                ),
        )
        .child(
            div()
                .id("find-close")
                .role(Role::Button)
                .aria_label("Close find bar")
                .w(px(22.))
                .h(px(24.))
                .rounded(px(4.))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .tooltip(keybind_tooltip("Close", Some("Esc"), theme))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.close_find_in_page(window, cx);
                }))
                .child(icon_svg(Icon::Close, 12., theme.muted)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_counter_and_case_matching_work_cleanly() {
        let mut st = FindBarState::default();
        assert_eq!(st.counter_label(), None);

        st.query = "Omasium".into();
        assert_eq!(st.counter_label(), Some(("…".into(), false)));

        st.has_result = true;
        assert_eq!(st.counter_label(), Some(("0 / 0".into(), true)));

        st.total_matches = 5;
        st.active_match = 2;
        assert_eq!(st.counter_label(), Some(("2 / 5".into(), false)));

        assert_eq!(
            count_text_matches("Omasium builds omasium for OMASIUM", "omasium", false),
            3
        );
        assert_eq!(
            count_text_matches("Omasium builds omasium for OMASIUM", "omasium", true),
            1
        );
    }
}

//! Docked Chromium DevTools drawer chrome (`F12` / `Ctrl+Shift+I` / right-click `Inspect`).
//!
//! Renders an Omarchy-themed `28 px` header bar above the live offscreen CEF
//! DevTools view (bottom or right dock with resizable divider), keeping every
//! DevTools panel (Elements, Console, Sources, Network, Performance, Application)
//! natively inside the Omasium window.

use gpui::{Context, FontWeight, MouseButton, Role, div, prelude::*, px, rgb};
use omasium_engine::ViewId;

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg, keybind_tooltip};

/// Dock edge for the DevTools drawer/header state.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DevToolsDock {
    #[default]
    Bottom,
    Right,
}

#[allow(dead_code)]
impl DevToolsDock {
    #[must_use]
    pub const fn default_size_px(self) -> f32 {
        match self {
            Self::Bottom => 320.0,
            Self::Right => 440.0,
        }
    }

    #[must_use]
    pub const fn min_size_px(self) -> f32 {
        match self {
            Self::Bottom => 180.0,
            Self::Right => 280.0,
        }
    }

    #[must_use]
    pub fn clamp_size(self, requested: f32, viewport_span: f32) -> f32 {
        let min_px = self.min_size_px();
        let max_px = (viewport_span * 0.72).max(min_px);
        requested.clamp(min_px, max_px).round()
    }
}

/// Live docked DevTools state tracked by [`Shell`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DevToolsDrawerState {
    pub target_view_id: ViewId,
    pub devtools_view_id: ViewId,
    pub dock: DevToolsDock,
    pub size_px: f32,
    pub focused: bool,
    pub inspect_picker_active: bool,
    pub agent_picker_document: Option<u64>,
}

impl DevToolsDrawerState {
    #[must_use]
    pub fn new(target_view_id: ViewId, devtools_view_id: ViewId, dock: DevToolsDock) -> Self {
        Self {
            target_view_id,
            devtools_view_id,
            dock,
            size_px: dock.default_size_px(),
            focused: false,
            inspect_picker_active: false,
            agent_picker_document: None,
        }
    }
}

/// Compact `28 px` Omarchy-themed header bar rendered above the docked DevTools view.
pub fn render_devtools_header(
    state: DevToolsDrawerState,
    target_host: &str,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let hover_bg = theme.hover_fill();
    let active_bg = theme.wash;
    let host_label = if target_host.trim().is_empty() {
        "Active page".to_owned()
    } else {
        target_host.to_owned()
    };
    let picker_active = state.inspect_picker_active;

    div()
        .id("devtools-drawer-header")
        .flex_none()
        .w_full()
        .h(px(28.))
        .px(px(8.))
        .bg(rgb(theme.field))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .id("devtools-inspect-picker")
                        .role(Role::Button)
                        .aria_label("Select an element in the page to inspect it")
                        .h(px(22.))
                        .px(px(6.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .when(picker_active, |el| {
                            el.bg(rgb(active_bg))
                                .border_1()
                                .border_color(rgb(theme.accent))
                        })
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .tooltip(keybind_tooltip(
                            "Select an element on the page to inspect",
                            Some("Right-click → Inspect"),
                            theme,
                        ))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_inspect_picker(window, cx);
                        }))
                        .child(icon_svg(
                            Icon::Crosshair,
                            13.,
                            if picker_active {
                                theme.accent
                            } else {
                                theme.foreground
                            },
                        ))
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if picker_active {
                                    theme.accent
                                } else {
                                    theme.foreground
                                }))
                                .child(if picker_active {
                                    "Click element on page…"
                                } else {
                                    "Inspect element"
                                }),
                        ),
                )
                .child(div().w(px(1.)).h(px(12.)).bg(rgb(theme.hairline)))
                .child(
                    div()
                        .id("devtools-agent-picker")
                        .role(Role::Button)
                        .aria_label("Inspect to Agent")
                        .cursor_pointer()
                        .px(px(6.))
                        .rounded(px(4.))
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.foreground))
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.toggle_agent_picker(window, cx)),
                        )
                        .child("Inspect to Agent"),
                )
                .child(icon_svg(Icon::Code, 13., theme.accent))
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child("DevTools attached"),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(format!("· {host_label}")),
                ),
        )
        .child(
            div().flex_none().flex().items_center().gap(px(4.)).child(
                div()
                    .id("devtools-close")
                    .role(Role::Button)
                    .aria_label("Close DevTools")
                    .h(px(22.))
                    .px(px(6.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .hover(move |s| s.bg(rgb(hover_bg)))
                    .tooltip(keybind_tooltip("Close DevTools", Some("F12"), theme))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_devtools(window, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .child("Close"),
                    )
                    .child(icon_svg(Icon::Close, 12., theme.muted)),
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devtools_dock_clamps_reasonably_on_narrow_and_wide_viewports() {
        assert_eq!(DevToolsDock::Bottom.clamp_size(50.0, 900.0), 180.0);
        assert_eq!(DevToolsDock::Bottom.clamp_size(320.0, 900.0), 320.0);
        assert_eq!(DevToolsDock::Bottom.clamp_size(800.0, 900.0), 648.0);
        assert_eq!(DevToolsDock::Right.clamp_size(100.0, 1200.0), 280.0);
        assert_eq!(DevToolsDock::Right.clamp_size(440.0, 1200.0), 440.0);
    }
}

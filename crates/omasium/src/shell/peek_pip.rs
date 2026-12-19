//! Multi-Window Launch Modes, Little Omasium Peek (`--peek`, `app_id = omasium-peek`),
//! and Floating Picture-in-Picture (`Ctrl+Alt+P`, `app_id = omasium-pip`) (`BWB-1683`, `BWB-1689`).
//!
//! All three window classes match `omasium_omarchy::OmasiumHyprlandRules` verbatim so
//! Hyprland tiles full browser windows, floats centered Peek popups, and pins compact
//! floating PiP players cleanly.

use gpui::{Context, FontWeight, Role, div, prelude::*, px, rgb, size};
use omasium_omarchy::{OMASIUM_APP_ID, OMASIUM_PEEK_APP_ID, OMASIUM_PIP_APP_ID};

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg, keybind_tooltip};
use super::origin::classify_origin;

/// Wayland window role determining `app_id`, default size, chrome layout, and history policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WindowMode {
    /// Full multi-tab browser window (`app_id = "omasium"`).
    #[default]
    Browser,
    App,
    /// Ephemeral floating Little Omasium Peek window (`app_id = "omasium-peek"`).
    /// Zero left rail, zero right panel, ephemeral history, `Ctrl+O` promotes to Main window.
    Peek,
    /// Compact floating Picture-in-Picture window (`app_id = "omasium-pip"`).
    Pip,
}

impl WindowMode {
    /// Canonical Wayland `app_id` aligned with `omasium_omarchy::OmasiumHyprlandRules`.
    #[must_use]
    pub const fn app_id(self) -> &'static str {
        match self {
            Self::Browser => OMASIUM_APP_ID,
            Self::App => "omasium-app",
            Self::Peek => OMASIUM_PEEK_APP_ID,
            Self::Pip => OMASIUM_PIP_APP_ID,
        }
    }

    /// Human-readable Wayland window title prefix.
    #[must_use]
    pub const fn window_title(self) -> &'static str {
        match self {
            Self::Browser => "omasium",
            Self::App => "Omasium App",
            Self::Peek => "Omasium Peek",
            Self::Pip => "Omasium Floating Tab",
        }
    }

    /// Default initial logical window dimensions `(width, height)`.
    #[must_use]
    pub fn default_size(self) -> gpui::Size<gpui::Pixels> {
        match self {
            Self::Browser | Self::App => size(px(1160.), px(720.)),
            Self::Peek => size(px(920.), px(640.)),
            Self::Pip => size(px(480.), px(270.)),
        }
    }

    /// Minimum allowed logical window dimensions.
    #[must_use]
    pub fn min_size(self) -> gpui::Size<gpui::Pixels> {
        match self {
            Self::Browser | Self::App => size(px(320.), px(280.)),
            Self::Peek => size(px(420.), px(320.)),
            Self::Pip => size(px(320.), px(180.)),
        }
    }

    /// Peek and PiP windows stay strictly ephemeral and never pollute visited history.
    #[must_use]
    pub const fn is_ephemeral(self) -> bool {
        matches!(self, Self::Peek | Self::Pip)
    }

    /// Secondary windows (Peek, PiP, or detached/new windows) skip claiming the primary
    /// `omasium-broker` Unix socket when another Omasium instance is already bound.
    #[must_use]
    pub const fn is_minimal_chrome(self) -> bool {
        matches!(self, Self::Peek | Self::Pip | Self::App)
    }
}

/// Minimal `34 px` floating Little Omasium Peek bar (`← → ↻ [origin] [Open in Main ⌃O] [×]`).
pub fn render_peek_bar(
    url: &str,
    title: &str,
    can_go_back: bool,
    can_go_forward: bool,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let hover_bg = theme.hover_fill();
    let origin = classify_origin(url);
    let badge_color = if origin.is_insecure_warning() {
        theme.danger
    } else if url.starts_with("https://") {
        theme.muted
    } else {
        theme.accent
    };
    let display_label = if !origin.host.is_empty() {
        origin.host
    } else if !title.is_empty() {
        title.to_owned()
    } else {
        url.to_owned()
    };

    div()
        .id("omasium-peek-bar")
        .flex_none()
        .h(px(34.))
        .w_full()
        .px(px(8.))
        .bg(rgb(theme.field))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .id("peek-back")
                .role(Role::Button)
                .w(px(24.))
                .h(px(24.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .when(can_go_back, |el| {
                    el.cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .on_click(cx.listener(|this, _, window, cx| this.navigate_back(window, cx)))
                })
                .child(icon_svg(
                    Icon::ArrowLeft,
                    14.,
                    if can_go_back {
                        theme.foreground
                    } else {
                        theme.hairline
                    },
                )),
        )
        .child(
            div()
                .id("peek-forward")
                .role(Role::Button)
                .w(px(24.))
                .h(px(24.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .when(can_go_forward, |el| {
                    el.cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.navigate_forward(window, cx)),
                        )
                })
                .child(icon_svg(
                    Icon::ArrowRight,
                    14.,
                    if can_go_forward {
                        theme.foreground
                    } else {
                        theme.hairline
                    },
                )),
        )
        .child(
            div()
                .id("peek-reload")
                .role(Role::Button)
                .cursor_pointer()
                .w(px(24.))
                .h(px(24.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .on_click(cx.listener(|this, _, window, cx| this.reload_active_tab(window, cx)))
                .child(icon_svg(Icon::Reload, 13., theme.muted)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h(px(24.))
                .px(px(10.))
                .rounded(px(6.))
                .bg(rgb(theme.background))
                .border_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_none()
                        .px(px(5.))
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(rgb(theme.selection))
                        .text_size(px(10.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.accent))
                        .child("Peek"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(badge_color))
                        .child(display_label),
                ),
        )
        .child(
            div()
                .id("peek-promote")
                .role(Role::Button)
                .cursor_pointer()
                .flex_none()
                .h(px(24.))
                .px(px(9.))
                .rounded(px(6.))
                .border_1()
                .border_color(rgb(theme.border))
                .bg(rgb(theme.selection))
                .hover(move |s| s.bg(rgb(hover_bg)))
                .flex()
                .items_center()
                .gap(px(5.))
                .text_size(px(theme.text_meta()))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme.foreground))
                .tooltip(keybind_tooltip(
                    "Open in main window",
                    Some("Ctrl O"),
                    theme,
                ))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.promote_peek_to_main(window, cx);
                }))
                .child(icon_svg(Icon::ExternalLink, 12., theme.accent))
                .child("Open in Main"),
        )
        .child(
            div()
                .id("peek-close")
                .role(Role::Button)
                .cursor_pointer()
                .w(px(24.))
                .h(px(24.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .tooltip(keybind_tooltip("Close Peek", Some("Esc"), theme))
                .on_click(cx.listener(|_, _, window, _| {
                    window.remove_window();
                }))
                .child(icon_svg(Icon::Close, 14., theme.muted)),
        )
}

/// Compact `26 px` floating Picture-in-Picture top bar (`[PiP] [title] [Return to tab] [×]`).
pub fn render_pip_bar(title: &str, theme: &Theme, cx: &Context<Shell>) -> impl IntoElement + use<> {
    let hover_bg = theme.hover_fill();
    div()
        .id("omasium-pip-bar")
        .flex_none()
        .h(px(26.))
        .w_full()
        .px(px(8.))
        .bg(rgb(theme.field))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .flex_none()
                .px(px(5.))
                .py(px(1.))
                .rounded(px(4.))
                .bg(rgb(theme.selection))
                .text_size(px(10.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme.accent))
                .child("Floating tab"),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.foreground))
                .child(if title.is_empty() {
                    "Floating tab".to_owned()
                } else {
                    title.to_owned()
                }),
        )
        .child(
            div()
                .id("pip-return")
                .role(Role::Button)
                .cursor_pointer()
                .flex_none()
                .h(px(20.))
                .px(px(7.))
                .rounded(px(4.))
                .border_1()
                .border_color(rgb(theme.hairline))
                .hover(move |s| s.bg(rgb(hover_bg)))
                .flex()
                .items_center()
                .text_size(px(10.))
                .text_color(rgb(theme.muted))
                .tooltip(keybind_tooltip(
                    "Return to main window",
                    Some("Ctrl O"),
                    theme,
                ))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.promote_peek_to_main(window, cx);
                }))
                .child("Return"),
        )
        .child(
            div()
                .id("pip-close")
                .role(Role::Button)
                .cursor_pointer()
                .w(px(20.))
                .h(px(20.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .on_click(cx.listener(|_, _, window, _| {
                    window.remove_window();
                }))
                .child(icon_svg(Icon::Close, 12., theme.muted)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_omarchy::OmasiumHyprlandRules;

    #[test]
    fn window_modes_match_hyprland_rules_app_ids_verbatim() {
        assert_eq!(WindowMode::Browser.app_id(), "omasium");
        assert_eq!(WindowMode::Peek.app_id(), "omasium-peek");
        assert_eq!(WindowMode::Pip.app_id(), "omasium-pip");
        let rules = OmasiumHyprlandRules::default()
            .render_hyprland_057_conf()
            .unwrap();
        assert!(rules.contains(WindowMode::Peek.app_id()));
        assert!(rules.contains(WindowMode::Pip.app_id()));
        assert!(!WindowMode::Browser.is_ephemeral());
        assert!(WindowMode::Peek.is_ephemeral());
        assert!(WindowMode::Pip.is_ephemeral());
    }
}

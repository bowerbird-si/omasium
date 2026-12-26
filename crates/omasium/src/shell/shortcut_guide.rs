//! Keyboard Shortcut Guide modal (`Ctrl+?`, matching `mockups/keys.html`).
//!
//! 2×2 hairline-grid reference (`Go to`, `Move`, `View`, `Right Panel & CLI`) with
//! crisp spaced mono keycaps plus an interactive bottom bar toggling per-host
//! `Pass Ctrl K to <host>` passthrough.

use gpui::{
    AnyElement, Context, FontWeight, KeyDownEvent, MouseButton, Role, div, prelude::*, px, rgb,
};

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg, keybind_tooltip};
use super::origin::host_from_url;

struct ShortcutEntry {
    label: &'static str,
    keys: &'static [&'static str],
}

struct ShortcutGroup {
    heading: &'static str,
    rows: &'static [ShortcutEntry],
}

const GO_TO_GROUP: ShortcutGroup = ShortcutGroup {
    heading: "Go to",
    rows: &[
        ShortcutEntry {
            label: "Command palette",
            keys: &["Ctrl", "K"],
        },
        ShortcutEntry {
            label: "New tab",
            keys: &["Ctrl", "T"],
        },
        ShortcutEntry {
            label: "Address bar",
            keys: &["Ctrl", "L"],
        },
        ShortcutEntry {
            label: "Archive",
            keys: &["Ctrl", "H"],
        },
        ShortcutEntry {
            label: "Downloads",
            keys: &["Ctrl", "J"],
        },
        ShortcutEntry {
            label: "Tab overview",
            keys: &["Ctrl", "⇧", "A"],
        },
        ShortcutEntry {
            label: "Settings / Control Centre",
            keys: &["Ctrl", ","],
        },
    ],
};

const MOVE_GROUP: ShortcutGroup = ShortcutGroup {
    heading: "Move",
    rows: &[
        ShortcutEntry {
            label: "Switch workspace",
            keys: &["Ctrl", "⇧", "J"],
        },
        ShortcutEntry {
            label: "Private workspace",
            keys: &["Ctrl", "⇧", "N"],
        },
        ShortcutEntry {
            label: "Workspace 1–9",
            keys: &["Alt", "1–9"],
        },
        ShortcutEntry {
            label: "Recent tab",
            keys: &["Ctrl", "Tab"],
        },
        ShortcutEntry {
            label: "Tab 1–9",
            keys: &["Ctrl", "1–9"],
        },
        ShortcutEntry {
            label: "Close / Reopen tab",
            keys: &["Ctrl", "W"],
        },
        ShortcutEntry {
            label: "Mute tab",
            keys: &["Alt", "⇧", "M"],
        },
    ],
};

const VIEW_GROUP: ShortcutGroup = ShortcutGroup {
    heading: "View",
    rows: &[
        ShortcutEntry {
            label: "Toggle rail",
            keys: &["Ctrl", "⇧", "B"],
        },
        ShortcutEntry {
            label: "Reader mode",
            keys: &["Ctrl", "Alt", "R"],
        },
        ShortcutEntry {
            label: "Raw Markdown",
            keys: &["Ctrl", "Alt", "M"],
        },
        ShortcutEntry {
            label: "Copy Markdown",
            keys: &["Ctrl", "⇧", "M"],
        },
        ShortcutEntry {
            label: "Zoom in / out / reset",
            keys: &["Ctrl", "+/-/0"],
        },
        ShortcutEntry {
            label: "Find in page",
            keys: &["Ctrl", "F"],
        },
        ShortcutEntry {
            label: "Inspect / DevTools",
            keys: &["F12"],
        },
        ShortcutEntry {
            label: "View source / Print PDF",
            keys: &["Ctrl", "U / P"],
        },
        ShortcutEntry {
            label: "Fullscreen",
            keys: &["F11"],
        },
    ],
};

const PANEL_GROUP: ShortcutGroup = ShortcutGroup {
    heading: "Right Panel & CLI",
    rows: &[
        ShortcutEntry {
            label: "Right panel",
            keys: &["Ctrl", "Alt", "B"],
        },
        ShortcutEntry {
            label: "Maximize panel",
            keys: &["Ctrl", "Alt", "E"],
        },
        ShortcutEntry {
            label: "Page / workspace note",
            keys: &["Ctrl", "Alt", "N"],
        },
        ShortcutEntry {
            label: "Omarchy Agent",
            keys: &["Ctrl", "Alt", "A"],
        },
        ShortcutEntry {
            label: "Save to Reading List",
            keys: &["Ctrl", "Alt", "D"],
        },
        ShortcutEntry {
            label: "Vault autofill",
            keys: &["Ctrl", "⇧", "\\"],
        },
        ShortcutEntry {
            label: "Keyboard shortcuts",
            keys: &["Ctrl", "?"],
        },
    ],
};

fn keycap(text: &'static str, theme: &Theme) -> AnyElement {
    div()
        .px(px(5.5))
        .py(px(1.5))
        .rounded(px(4.))
        .bg(rgb(theme.wash))
        .border_1()
        .border_color(rgb(theme.hairline))
        .font_family(theme.font_mono.clone())
        .text_size(px(theme.text_meta()))
        .text_color(rgb(theme.foreground))
        .child(text)
        .into_any_element()
}

fn render_group(group: &ShortcutGroup, theme: &Theme) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .p(px(18.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .text_size(px(theme.text_meta()))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme.muted))
                .child(group.heading),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .children(group.rows.iter().map(|row| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(theme.text_ui()))
                                .text_color(rgb(theme.foreground))
                                .child(row.label),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .children(row.keys.iter().map(|k| keycap(k, theme))),
                        )
                })),
        )
        .into_any_element()
}

/// Render the 2×2 hairline-grid Keyboard Shortcut Guide modal (`Ctrl+?`).
pub fn render_shortcut_guide_modal(
    committed_address: &str,
    passthrough_ctrl_k: bool,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let host = host_from_url(committed_address);
    let has_web_host = !host.is_empty() && !committed_address.starts_with("omasium://");
    let hover_bg = theme.hover_fill();
    let pass_label = if has_web_host {
        format!("Pass Ctrl K to {host}")
    } else {
        "Pass Ctrl K to site".to_owned()
    };

    div()
        .id("shortcut-guide-modal")
        .role(Role::Dialog)
        .aria_label("Keyboard shortcuts")
        .a11y_synthetic_children(|builder| {
            builder.parent_node().set_modal();
        })
        .w(px(740.))
        .max_w_full()
        .rounded(px(10.))
        .overflow_hidden()
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
        .flex()
        .flex_col()
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            if event.keystroke.key == "escape" {
                this.dismiss_overlay(None, window, cx);
                cx.stop_propagation();
            }
        }))
        // Header
        .child(
            div()
                .px(px(18.))
                .py(px(13.))
                .border_b_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(icon_svg(Icon::Keyboard, 16., theme.accent))
                        .child(
                            div()
                                .text_size(px(theme.text_title()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child("Keyboard shortcuts"),
                        ),
                )
                .child(
                    div()
                        .id("shortcut-guide-close")
                        .role(Role::Button)
                        .aria_label("Close keyboard shortcuts")
                        .cursor_pointer()
                        .w(px(26.))
                        .h(px(26.))
                        .rounded(px(5.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .tooltip(keybind_tooltip("Close", Some("Esc"), theme))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dismiss_overlay(None, window, cx);
                        }))
                        .child(icon_svg(Icon::Close, 15., theme.muted)),
                ),
        )
        // Top row of 2×2 hairline grid (`Go to` | `Move`)
        .child(
            div()
                .w_full()
                .border_b_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .child(render_group(&GO_TO_GROUP, theme))
                .child(div().w(px(1.)).bg(rgb(theme.hairline)))
                .child(render_group(&MOVE_GROUP, theme)),
        )
        // Bottom row of 2×2 hairline grid (`View` | `Right Panel & CLI`)
        .child(
            div()
                .w_full()
                .flex()
                .child(render_group(&VIEW_GROUP, theme))
                .child(div().w(px(1.)).bg(rgb(theme.hairline)))
                .child(render_group(&PANEL_GROUP, theme)),
        )
        // Bottom bar: interactive `Pass Ctrl K to <host>` checkbox + held-Ctrl / Super hint
        .child(
            div()
                .px(px(18.))
                .py(px(11.))
                .bg(rgb(theme.field))
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .id("shortcut-guide-pass-ctrl-k")
                        .role(Role::CheckBox)
                        .aria_toggled(passthrough_ctrl_k && has_web_host)
                        .aria_label(pass_label.clone())
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .when(has_web_host, |el| {
                            el.cursor_pointer().on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_passthrough_ctrl_k_for_active_host(cx);
                            }))
                        })
                        .child(
                            div()
                                .w(px(15.))
                                .h(px(15.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(rgb(if passthrough_ctrl_k && has_web_host {
                                    theme.accent
                                } else {
                                    theme.border
                                }))
                                .bg(rgb(if passthrough_ctrl_k && has_web_host {
                                    theme.accent
                                } else {
                                    theme.background
                                }))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(passthrough_ctrl_k && has_web_host, |box_el| {
                                    box_el.child(icon_svg(Icon::Check, 11., theme.background))
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(if has_web_host {
                                    theme.foreground
                                } else {
                                    theme.muted
                                }))
                                .child(pass_label),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child("Hold Ctrl for keys in the rail · Super for Which Key"),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_guide_groups_cover_core_wave2_bindings() {
        let all_labels: Vec<&str> = [&GO_TO_GROUP, &MOVE_GROUP, &VIEW_GROUP, &PANEL_GROUP]
            .iter()
            .flat_map(|g| g.rows.iter().map(|r| r.label))
            .collect();
        assert!(all_labels.contains(&"Command palette"));
        assert!(all_labels.contains(&"New tab"));
        assert!(all_labels.contains(&"Tab overview"));
        assert!(all_labels.contains(&"Keyboard shortcuts"));
        assert!(all_labels.contains(&"Mute tab"));
    }
}

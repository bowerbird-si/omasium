//! Fixed 30 px zero-jump top chrome bar (`BWB-1497`, `BWB-1498`,
//! `docs/right-panel.md` §1).
//!
//! Spatial invariants:
//! - Exact 30 px height spanning the full window width.
//! - Left cluster (`◧` + quiet workspace/profile chip) stays at the exact same
//!   top-left pixel coordinates whether the left rail is open or folded (0 px travel).
//! - Center: inspectable Origin Pill (conspicuous warning styling for insecure
//!   non-localhost `http://`, quiet clean styling for HTTPS and `omasium://`),
//!   transitioning cleanly into the editable URL/search input on click or `Ctrl+L`,
//!   plus compact `⌕` search trigger.
//! - Right cluster: `◨` Right Panel toggle pinned alone on the far right with a
//!   reserved quiet `•` accent-dot slot and 0 px right chrome when closed.

use gpui::accesskit::Action as A11yActionKind;
use gpui::{Context, Entity, FontWeight, MouseButton, Role, div, prelude::*, px, rgb, rgba};
use gpui_base::input::{Input as AddressInput, InputState};

use crate::{Shell, Theme};

use super::layout::{
    TOP_BAR_BUTTON_HEIGHT, TOP_BAR_BUTTON_WIDTH, TOP_BAR_GAP, TOP_BAR_HEIGHT, TOP_BAR_PADDING_X,
};
use super::origin::{OriginSecurity, classify_origin};
use super::views::OverlayKind;

/// Warning accent color (Gruvbox warm red) for conspicuous insecure non-localhost HTTP.
const INSECURE_RED: u32 = 0xea6962;
const INSECURE_TINT_RGBA: u32 = 0xea696226;

#[allow(clippy::too_many_arguments)]
pub fn render_top_bar(
    committed_url: &str,
    workspace_label: &str,
    address_entity: &Entity<InputState>,
    rail_open: bool,
    right_panel_open: bool,
    has_note: bool,
    reader_active: bool,
    editing: bool,
    invalid: bool,
    busy: bool,
    palette_open: bool,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let origin = classify_origin(committed_url);
    let insecure = origin.is_insecure_warning();
    let workspace_chip_text = workspace_label.to_owned();
    let dialog_entity = cx.entity().downgrade();

    let rail_toggle = div()
        .id("rail-toggle")
        .role(Role::Button)
        .aria_label("Toggle left rail")
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(13.))
        .bg(rgb(if rail_open {
            theme.selection
        } else {
            theme.field
        }))
        .text_color(rgb(if rail_open {
            theme.accent
        } else {
            theme.secondary
        }))
        .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
        .on_click(cx.listener(|this, _, window, cx| this.toggle_rail(window, cx)))
        .child("◧");

    let workspace_chip = div()
        .id("workspace-chip")
        .role(Role::Button)
        .aria_label(format!("Workspace {workspace_chip_text}"))
        .flex_none()
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .px(px(6.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .gap(px(4.))
        .cursor_pointer()
        .text_size(px((theme.size - 0.5).max(11.)))
        .text_color(rgb(theme.foreground))
        .hover(|s| s.bg(rgb(theme.selection)))
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_overlay(OverlayKind::WorkspaceDropdown, window, cx)
        }))
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .child(workspace_chip_text),
        )
        .child(
            div()
                .text_size(px(9.))
                .text_color(rgb(theme.secondary))
                .child("▾"),
        );

    let left_cluster = div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(TOP_BAR_GAP))
        .child(rail_toggle)
        .child(workspace_chip);

    // Leading identity/security badge inside the Origin Pill also serves as the
    // accessible "Page details" trigger (`scripts/a11y-smoke` + site-info UX).
    let identity_badge = div()
        .id("Page details")
        .role(Role::Button)
        .aria_label("Page details")
        .flex_none()
        .h(px(18.))
        .px(px(if insecure { 5. } else { 3. }))
        .rounded(px(3.))
        .flex()
        .items_center()
        .gap(px(4.))
        .cursor_pointer()
        .when(insecure, |b| b.bg(rgba(INSECURE_TINT_RGBA)))
        .text_color(rgb(match origin.security {
            OriginSecurity::Insecure => INSECURE_RED,
            OriginSecurity::Secure => theme.accent,
            OriginSecurity::LocalHttp | OriginSecurity::Internal | OriginSecurity::Blank => {
                theme.secondary
            }
        }))
        .hover(|s| s.bg(rgb(theme.selection)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            // Prevent the enclosing Origin Pill from entering URL edit mode.
            cx.stop_propagation();
        })
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_overlay(OverlayKind::Dialog, window, cx);
        }))
        .on_a11y_action(A11yActionKind::Click, move |_, window, cx| {
            let _ = dialog_entity.update(cx, |this, cx| {
                this.open_overlay(OverlayKind::Dialog, window, cx);
            });
        })
        .child(div().text_size(px(11.)).child(origin.badge_glyph()))
        .when(insecure, |b| {
            b.child(
                div()
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Not secure"),
            )
        });

    let pill_border = if invalid {
        rgb(theme.sun)
    } else if editing {
        rgb(theme.accent)
    } else if insecure {
        rgb(INSECURE_RED)
    } else {
        rgb(theme.border)
    };

    let origin_pill = div()
        .id("origin-pill-shell")
        .flex_1()
        .min_w_0()
        .max_w(px(580.))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .px(px(6.))
        .rounded(px(5.))
        .flex()
        .items_center()
        .gap(px(5.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(pill_border)
        .text_size(px((theme.size - 0.5).max(11.)))
        .child(identity_badge)
        .map(|pill| {
            if editing {
                pill.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(AddressInput::new(address_entity)),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(10.))
                        .text_color(rgb(if invalid { theme.sun } else { theme.secondary }))
                        .child(if invalid { "!" } else { "↵" }),
                )
            } else {
                let scheme = origin.scheme_prefix.clone();
                let host = origin.host.clone();
                let path = origin.path.clone();
                let full_label = if origin.full_url.is_empty() {
                    "Address".to_owned()
                } else {
                    format!("Address: {}", origin.full_url)
                };
                pill.child(
                    div()
                        .id("origin-pill")
                        .role(Role::Button)
                        .aria_label(full_label)
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .cursor_text()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.begin_address_edit(window, cx);
                        }))
                        .when(!scheme.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .text_color(rgb(if insecure {
                                        INSECURE_RED
                                    } else {
                                        theme.secondary
                                    }))
                                    .child(scheme),
                            )
                        })
                        .child(
                            div()
                                .flex_none()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if origin.security == OriginSecurity::Blank {
                                    theme.secondary
                                } else {
                                    theme.foreground
                                }))
                                .child(host),
                        )
                        .when(!path.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(rgb(theme.secondary))
                                    .child(path),
                            )
                        }),
                )
                .when(busy, |pill| {
                    pill.child(
                        div()
                            .flex_none()
                            .text_size(px(10.))
                            .text_color(rgb(theme.accent))
                            .child("◌"),
                    )
                })
                .child(
                    div()
                        .id("origin-reader-toggle")
                        .role(Role::Button)
                        .aria_label("Toggle Reader Mode")
                        .flex_none()
                        .h(px(18.))
                        .px(px(4.))
                        .rounded(px(3.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_size(px(10.))
                        .bg(rgb(if reader_active {
                            theme.selection
                        } else {
                            theme.background
                        }))
                        .text_color(rgb(if reader_active {
                            theme.accent
                        } else {
                            theme.secondary
                        }))
                        .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_reader_mode(window, cx);
                        }))
                        .child("Aa"),
                )
            }
        });

    let search_trigger = div()
        .id("search-trigger")
        .role(Role::Button)
        .aria_label("Search or command palette")
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(13.))
        .bg(rgb(if palette_open {
            theme.selection
        } else {
            theme.field
        }))
        .text_color(rgb(if palette_open {
            theme.accent
        } else {
            theme.secondary
        }))
        .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_overlay(OverlayKind::Palette, window, cx);
        }))
        .child("⌕");

    let center_cluster = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .child(origin_pill)
        .child(search_trigger);

    // Pinned ALONE on the far right with a reserved quiet `•` accent-dot slot.
    let right_panel_toggle = div()
        .id("right-panel-toggle")
        .role(Role::Button)
        .aria_label("Toggle right panel")
        .relative()
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(13.))
        .bg(rgb(if right_panel_open {
            theme.selection
        } else {
            theme.field
        }))
        .text_color(rgb(if right_panel_open {
            theme.accent
        } else {
            theme.secondary
        }))
        .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
        .on_click(cx.listener(|this, _, window, cx| this.toggle_right_panel(window, cx)))
        .child("◨")
        .child(
            // Reserved 5×5 dot slot: zero layout shift when a page note is present.
            div()
                .absolute()
                .top(px(3.))
                .right(px(3.))
                .size(px(5.))
                .rounded_full()
                .when(has_note, |dot| dot.bg(rgb(theme.accent))),
        );

    div()
        .id("top-chrome-bar")
        .flex_none()
        .w_full()
        .h(px(TOP_BAR_HEIGHT))
        .px(px(TOP_BAR_PADDING_X))
        .flex()
        .items_center()
        .gap(px(TOP_BAR_GAP))
        .bg(rgb(theme.field))
        .border_b_1()
        .border_color(rgb(theme.border))
        .child(left_cluster)
        .child(center_cluster)
        .child(right_panel_toggle)
}

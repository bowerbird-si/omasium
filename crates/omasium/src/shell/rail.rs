//! Quiet vertical left rail (`BWB-1496`, `docs/right-panel.md` §1).
//!
//! Layout invariants:
//! - ~232 px wide when expanded, collapses cleanly to 0 px via top-left `◧` / `Ctrl+Shift+B`.
//! - Optional pins section at top (omits empty headers and dividers when unpinned).
//! - Unlabelled ordered open-tab list driven directly by `omasium-core::BrowserState`.
//! - Held-`Ctrl` (180 ms) reveals `1..9` tab index badges in place of the fixed
//!   16×16 leading icon slot with **0 px layout shift**.
//! - Centered `+` button directly underneath the open tabs (Vivaldi style — NO "New tab" label).
//! - Quiet bottom-left footer holding ONLY `◷` Archive (`Ctrl+H`) and `▦` Tab Overview
//!   (`Ctrl+Shift+A`) — never sidebar collapse controls.

use gpui::{
    Context, FocusHandle, FontWeight, MouseButton, MouseDownEvent, Role, div, prelude::*, px, rgb,
    rgba,
};
use omasium_core::{PinId, RailEntry, TabId};
use omasium_engine::ViewId;

use crate::{Shell, Theme};

use super::cef_engine::ShellController;
use super::layout::{PanelPresentation, RAIL_WIDTH};
use super::origin::{OriginSecurity, classify_origin, tab_display_label};
use super::views::OverlayKind;

const INSECURE_RED: u32 = 0xea6962;

struct PinRow {
    slot: usize,
    pin_id: PinId,
    view_id: Option<ViewId>,
    label: String,
    is_active: bool,
    is_cold: bool,
    audible: bool,
    muted: bool,
}

struct TabRow {
    slot: usize,
    tab_id: TabId,
    view_id: Option<ViewId>,
    label: String,
    glyph: &'static str,
    is_active: bool,
    crashed: bool,
    insecure: bool,
    is_cold: bool,
    audible: bool,
    muted: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn render_left_rail(
    controller: &ShellController,
    presentation: PanelPresentation,
    rail_focus: &FocusHandle,
    ctrl_hints_visible: bool,
    active_overlay: Option<OverlayKind>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let active_tab_id = controller.active_tab_id();
    let entries = controller.rail_entries();

    let mut pin_rows: Vec<PinRow> = Vec::new();
    let mut tab_rows: Vec<TabRow> = Vec::new();

    for (idx, entry) in entries.into_iter().enumerate() {
        let slot = idx + 1;
        match entry {
            RailEntry::Pin(pin_id) => {
                if let Some(pin) = controller.pin(pin_id) {
                    let is_active = pin.tab_id.is_some() && pin.tab_id == active_tab_id;
                    let is_cold = pin.tab_id.is_none();
                    let label = tab_display_label(&pin.title, &pin.current_url);
                    let view_id = pin
                        .tab_id
                        .and_then(|tid| controller.tab(tid))
                        .and_then(|t| t.view_id);
                    let audio = view_id
                        .map(|vid| controller.view_audio_state(vid))
                        .unwrap_or_default();
                    pin_rows.push(PinRow {
                        slot,
                        pin_id,
                        view_id,
                        label,
                        is_active,
                        is_cold,
                        audible: audio.audible,
                        muted: audio.muted,
                    });
                }
            }
            RailEntry::Tab(tab_id) => {
                if let Some(tab) = controller.tab(tab_id) {
                    let is_active = active_tab_id == Some(tab_id);
                    let label = tab_display_label(&tab.title, &tab.current_url);
                    let origin = classify_origin(&tab.current_url);
                    let glyph = if tab.crashed {
                        "!"
                    } else if tab.is_loading {
                        "◌"
                    } else {
                        match origin.security {
                            OriginSecurity::Internal => "◎",
                            OriginSecurity::Insecure => "⚠",
                            OriginSecurity::LocalHttp => "⌂",
                            OriginSecurity::Secure | OriginSecurity::Blank => "·",
                        }
                    };
                    let insecure = origin.is_insecure_warning();
                    let audio = tab
                        .view_id
                        .map(|vid| controller.view_audio_state(vid))
                        .unwrap_or_default();
                    tab_rows.push(TabRow {
                        slot,
                        tab_id,
                        view_id: tab.view_id,
                        label,
                        glyph,
                        is_active,
                        crashed: tab.crashed,
                        insecure,
                        is_cold: tab.view_id.is_none(),
                        audible: audio.audible,
                        muted: audio.muted,
                    });
                }
            }
            RailEntry::SplitPair(_) | RailEntry::Folder { .. } => {}
        }
    }

    let has_pins = !pin_rows.is_empty();
    let theme_clone = theme.clone();

    let lead_slot =
        |slot: usize, glyph: &'static str, is_active: bool, crashed: bool, insecure: bool| {
            let show_badge = ctrl_hints_visible && slot <= 9;
            div()
                .flex_none()
                .w(px(16.))
                .h(px(16.))
                .rounded(px(3.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.))
                .when(show_badge, |box_el| {
                    box_el
                        .bg(rgb(theme_clone.accent))
                        .text_color(rgb(theme_clone.background))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(slot.to_string())
                })
                .when(!show_badge, |box_el| {
                    box_el
                        .text_color(rgb(if crashed || insecure {
                            INSECURE_RED
                        } else if is_active {
                            theme_clone.accent
                        } else {
                            theme_clone.secondary
                        }))
                        .child(glyph)
                })
        };

    let rail_list = div()
        .id("rail-tab-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(2.))
        // Optional pins section at top — omits empty headers & dividers when unpinned.
        .when(has_pins, |list| {
            list.children(pin_rows.into_iter().map(|row| {
                let PinRow {
                    slot,
                    pin_id,
                    view_id,
                    label,
                    is_active,
                    is_cold,
                    audible,
                    muted,
                } = row;
                div()
                    .id(("rail-pin", slot))
                    .role(Role::Button)
                    .aria_label(format!("Pinned: {label}"))
                    .h(px(28.))
                    .px(px(6.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .border_l_2()
                    .border_color(if is_active {
                        rgb(theme.accent)
                    } else {
                        rgba(0x00000000)
                    })
                    .bg(rgb(if is_active {
                        theme.selection
                    } else {
                        theme.field
                    }))
                    .text_color(rgb(if is_active {
                        theme.foreground
                    } else {
                        theme.secondary
                    }))
                    .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_pin(pin_id, window, cx);
                    }))
                    .child(lead_slot(slot, "◈", is_active, false, false))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(is_active, |t| t.font_weight(FontWeight::MEDIUM))
                            .child(label),
                    )
                    .when_some(
                        (audible || muted).then_some(view_id).flatten(),
                        |row, vid| {
                            row.child(
                                div()
                                    .id(("rail-pin-mute", slot))
                                    .role(Role::Button)
                                    .aria_label(if muted { "Unmute tab" } else { "Mute tab" })
                                    .flex_none()
                                    .w(px(18.))
                                    .h(px(18.))
                                    .rounded(px(3.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(10.))
                                    .text_color(rgb(if muted {
                                        theme.secondary
                                    } else {
                                        theme.accent
                                    }))
                                    .hover(|s| {
                                        s.bg(rgb(theme.background))
                                            .text_color(rgb(theme.foreground))
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_view_mute(vid, cx);
                                    }))
                                    .child(if muted { "🔇" } else { "🔊" }),
                            )
                        },
                    )
                    .when(is_cold, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .text_size(px(9.))
                                .text_color(rgb(theme.border))
                                .child("○"),
                        )
                    })
            }))
            .child(div().h(px(1.)).mx(px(4.)).my(px(4.)).bg(rgb(theme.border)))
        })
        // Unlabelled ordered open-tab list driven directly by `BrowserState`.
        .children(tab_rows.into_iter().map(|row| {
            let TabRow {
                slot,
                tab_id,
                view_id,
                label,
                glyph,
                is_active,
                crashed,
                insecure,
                is_cold,
                audible,
                muted,
            } = row;
            div()
                .id(("rail-tab", slot))
                .role(Role::Button)
                .aria_label(label.clone())
                .h(px(28.))
                .px(px(6.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .border_l_2()
                .border_color(if is_active {
                    rgb(theme.accent)
                } else {
                    rgba(0x00000000)
                })
                .bg(rgb(if is_active {
                    theme.selection
                } else {
                    theme.field
                }))
                .text_color(rgb(if is_active {
                    theme.foreground
                } else {
                    theme.secondary
                }))
                .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.close_tab_by_id(tab_id, window, cx);
                    }),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.activate_tab_by_id(tab_id, window, cx);
                }))
                .child(lead_slot(slot, glyph, is_active, crashed, insecure))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when(is_active, |t| t.font_weight(FontWeight::MEDIUM))
                        .child(label),
                )
                .when_some(
                    (audible || muted).then_some(view_id).flatten(),
                    |row, vid| {
                        row.child(
                            div()
                                .id(("rail-tab-mute", slot))
                                .role(Role::Button)
                                .aria_label(if muted { "Unmute tab" } else { "Mute tab" })
                                .flex_none()
                                .w(px(18.))
                                .h(px(18.))
                                .rounded(px(3.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(10.))
                                .text_color(rgb(if muted { theme.secondary } else { theme.accent }))
                                .hover(|s| {
                                    s.bg(rgb(theme.background))
                                        .text_color(rgb(theme.foreground))
                                })
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_view_mute(vid, cx);
                                }))
                                .child(if muted { "🔇" } else { "🔊" }),
                        )
                    },
                )
                .when(is_cold, |row| {
                    row.child(
                        div()
                            .flex_none()
                            .text_size(px(9.))
                            .text_color(rgb(theme.border))
                            .child("❄"),
                    )
                })
                .child(
                    div()
                        .id(("rail-tab-close", slot))
                        .role(Role::Button)
                        .aria_label("Close tab")
                        .flex_none()
                        .w(px(18.))
                        .h(px(18.))
                        .rounded(px(3.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .text_color(rgb(theme.secondary))
                        .hover(|s| {
                            s.bg(rgb(theme.background))
                                .text_color(rgb(theme.foreground))
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_tab_by_id(tab_id, window, cx);
                        }))
                        .child("×"),
                )
        }))
        // Centered `+` directly underneath the open tabs (Vivaldi style — NO "New tab" text label!).
        .child(
            div()
                .id("rail-new-tab")
                .role(Role::Button)
                .aria_label("New tab")
                .w_full()
                .h(px(26.))
                .mt(px(4.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(15.))
                .text_color(rgb(theme.secondary))
                .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                .on_click(cx.listener(|this, _, window, cx| this.open_new_tab(window, cx)))
                .child("+"),
        );

    // Quiet bottom-left footer holding ONLY `◷` Archive (`Ctrl+H`) and `▦` Tab Overview (`Ctrl+Shift+A`).
    let archive_active = active_overlay == Some(OverlayKind::Archive);
    let overview_active = active_overlay == Some(OverlayKind::TabOverview);
    let footer = div()
        .id("rail-footer")
        .flex_none()
        .pt(px(6.))
        .mt(px(4.))
        .border_t_1()
        .border_color(rgb(theme.border))
        .flex()
        .items_center()
        .gap(px(4.))
        .child(
            div()
                .id("footer-archive")
                .role(Role::Button)
                .aria_label("Archive")
                .flex_1()
                .h(px(26.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .cursor_pointer()
                .text_size(px((theme.size - 1.0).max(10.5)))
                .bg(rgb(if archive_active {
                    theme.selection
                } else {
                    theme.field
                }))
                .text_color(rgb(if archive_active {
                    theme.accent
                } else {
                    theme.secondary
                }))
                .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_overlay(OverlayKind::Archive, window, cx)
                }))
                .child("◷")
                .child("Archive"),
        )
        .child(
            div()
                .id("footer-overview")
                .role(Role::Button)
                .aria_label("Tab Overview")
                .flex_1()
                .h(px(26.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .cursor_pointer()
                .text_size(px((theme.size - 1.0).max(10.5)))
                .bg(rgb(if overview_active {
                    theme.selection
                } else {
                    theme.field
                }))
                .text_color(rgb(if overview_active {
                    theme.accent
                } else {
                    theme.secondary
                }))
                .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_overlay(OverlayKind::TabOverview, window, cx)
                }))
                .child("▦")
                .child("Overview"),
        );

    let is_overlay = presentation == PanelPresentation::Overlay;
    let rail_focus_handle = rail_focus.clone();
    div()
        .id("browser-rail")
        .track_focus(&rail_focus_handle)
        .w(px(RAIL_WIDTH))
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .px(px(6.))
        .py(px(6.))
        .bg(rgb(theme.field))
        .border_r_1()
        .border_color(rgb(if is_overlay {
            theme.accent
        } else {
            theme.border
        }))
        .text_size(px(theme.size.max(12.)))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.mark_focus_in_left_rail(cx);
            }),
        )
        .when(is_overlay, |rail| {
            rail.absolute()
                .top_0()
                .left_0()
                .bottom_0()
                .occlude()
                .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        })
        .child(rail_list)
        .child(footer)
}

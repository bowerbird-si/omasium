//! Quiet vertical left rail (`Fable 5.2`, `docs/right-panel.md` §1).
//!
//! Layout invariants:
//! - ~232 px wide when expanded, collapses cleanly to 0 px via top-left `[◧]` / `Ctrl+Shift+B`.
//! - Vivaldi-style top-of-rail workspace switcher (`.railHead`) by default (`rail_top`),
//!   scoping all pins/folders/tabs below it (`rail_top | topbar | rail_bottom`).
//! - Unified `30 px` row height, `2×14 px` inset active-tab accent pill (no curved
//!   border corner), real site favicons (`16×16` `ObjectFit::Contain` preserving original
//!   silhouette curves), and hover/active-only close `×` in a reserved `18 px` slot.
//! - Held-`Ctrl` (180 ms) reveals `1..9` tab index badges in place of the fixed
//!   `16×16` leading icon slot with **0 px layout shift**.
//! - Centered `+` button directly underneath open tabs opening the Arc-style `Ctrl+T`
//!   Command Palette in new-tab mode.
//! - Quiet bottom-left footer holding crisp SVG toggles for Archive (`Ctrl+H`),
//!   Tab Overview (`Ctrl+Shift+A`), and Keyboard Shortcuts (`Ctrl+?`), all with
//!   Omarchy hover keybind tooltips.

use std::sync::Arc;

use gpui::{
    Context, FocusHandle, FontWeight, Image, MouseButton, MouseDownEvent, Role, SharedString, div,
    prelude::*, px, rgb,
};
use omasium_core::{FolderId, PinId, RailEntry, TabId};
use omasium_engine::ViewId;

use crate::{Shell, Theme};

use super::cef_engine::ShellController;
use super::icons::{Icon, icon_svg, keybind_tooltip, render_site_favicon};
use super::layout::{PanelPresentation, RAIL_WIDTH, WorkspaceSwitcherPlacement};
use super::origin::{classify_origin, tab_display_label};
use super::views::OverlayKind;

struct PinRow {
    slot: usize,
    pin_id: PinId,
    view_id: Option<ViewId>,
    url: String,
    favicon: Option<Arc<Image>>,
    label: String,
    is_active: bool,
    is_cold: bool,
    audible: bool,
    muted: bool,
}

struct FolderRow {
    slot: usize,
    folder_id: FolderId,
    name: String,
    collapsed: bool,
    depth: u8,
}

struct TabRow {
    slot: usize,
    tab_id: TabId,
    view_id: Option<ViewId>,
    url: String,
    favicon: Option<Arc<Image>>,
    label: String,
    is_active: bool,
    is_split_member: bool,
    is_private: bool,
    is_loading: bool,
    crashed: bool,
    insecure: bool,
    is_cold: bool,
    audible: bool,
    muted: bool,
}

fn render_workspace_head(
    workspace_label: &str,
    is_private_workspace: bool,
    tab_count: usize,
    dropdown_open: bool,
    border_bottom: bool,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let hover_bg = theme.hover_fill();
    let label = workspace_label.to_owned();
    let icon_color = if dropdown_open || is_private_workspace {
        theme.accent
    } else {
        theme.muted
    };
    let head_icon = if is_private_workspace {
        Icon::PrivateMask
    } else {
        Icon::Workspace
    };

    div()
        .id("rail-workspace-switcher")
        .role(Role::Button)
        .aria_label(format!("Workspace {label}"))
        .flex_none()
        .w_full()
        .h(px(32.))
        .px(px(8.))
        .when(border_bottom, |el| {
            el.mb(px(4.)).border_b_1().border_color(rgb(theme.hairline))
        })
        .when(!border_bottom, |el| {
            el.mt(px(4.)).border_t_1().border_color(rgb(theme.hairline))
        })
        .rounded(px(5.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .cursor_pointer()
        .when(dropdown_open, |el| el.bg(rgb(hover_bg)))
        .hover(move |s| s.bg(rgb(hover_bg)))
        .tooltip(keybind_tooltip("Switch workspace", Some("Ctrl ⇧ J"), theme))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                this.open_workspace_context_menu(
                    f32::from(event.position.x),
                    f32::from(event.position.y),
                    window,
                    cx,
                );
            }),
        )
        .on_click(cx.listener(|this, _, window, cx| {
            this.toggle_overlay(OverlayKind::WorkspaceDropdown, window, cx);
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(icon_svg(head_icon, 14., icon_color))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(theme.text_ui()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if dropdown_open || is_private_workspace {
                            theme.accent
                        } else {
                            theme.foreground
                        }))
                        .child(label),
                )
                .child(icon_svg(Icon::ChevronDown, 12., theme.muted)),
        )
        .child(
            div()
                .flex_none()
                .font_family(theme.font_mono.clone())
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child(tab_count.to_string()),
        )
}

#[allow(clippy::too_many_arguments)]
pub fn render_left_rail(
    shell: &Shell,
    controller: &ShellController,
    presentation: PanelPresentation,
    workspace_placement: WorkspaceSwitcherPlacement,
    rail_focus: &FocusHandle,
    ctrl_hints_visible: bool,
    active_overlay: Option<OverlayKind>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let active_tab_id = controller.active_tab_id();
    let is_private_workspace = controller.is_private_workspace_active();
    let entries = controller.rail_entries();
    let workspace_label = controller.workspace_chip_label();
    let open_tab_count = controller.tab_count();
    let hover_bg = theme.hover_fill();

    let mut pin_rows: Vec<PinRow> = Vec::new();
    let mut folder_rows: Vec<FolderRow> = Vec::new();
    let mut tab_rows: Vec<TabRow> = Vec::new();
    let mut next_slot = 1usize;

    let mut push_tab_row = |tab_id: TabId, is_split_member: bool, slot: usize| {
        if let Some(tab) = controller.tab(tab_id) {
            let is_active = active_tab_id == Some(tab_id);
            let label = tab_display_label(&tab.title, &tab.current_url);
            let origin = classify_origin(&tab.current_url);
            let insecure = origin.is_insecure_warning();
            let audio = tab
                .view_id
                .map(|vid| controller.view_audio_state(vid))
                .unwrap_or_default();
            let favicon = shell
                .favicon_for_tab(tab.view_id, &tab.current_url)
                .cloned();
            tab_rows.push(TabRow {
                slot,
                tab_id,
                view_id: tab.view_id,
                url: tab.current_url.clone(),
                favicon,
                label,
                is_active,
                is_split_member,
                is_private: tab.is_private,
                is_loading: tab.is_loading,
                crashed: tab.crashed,
                insecure,
                is_cold: tab.view_id.is_none(),
                audible: audio.audible,
                muted: audio.muted,
            });
        }
    };

    for entry in entries {
        match entry {
            RailEntry::Pin(pin_id) => {
                let slot = next_slot;
                next_slot += 1;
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
                    let favicon = shell.favicon_for_tab(view_id, &pin.current_url).cloned();
                    pin_rows.push(PinRow {
                        slot,
                        pin_id,
                        view_id,
                        url: pin.current_url.clone(),
                        favicon,
                        label,
                        is_active,
                        is_cold,
                        audible: audio.audible,
                        muted: audio.muted,
                    });
                }
            }
            RailEntry::Folder {
                folder_id,
                collapsed,
                ..
            } => {
                let slot = next_slot;
                next_slot += 1;
                if let Some(folder) = controller.folder(folder_id) {
                    let depth = u8::from(folder.parent_folder_id.is_some());
                    folder_rows.push(FolderRow {
                        slot,
                        folder_id,
                        name: folder.title.clone(),
                        collapsed,
                        depth,
                    });
                }
            }
            RailEntry::Tab(tab_id) => {
                let slot = next_slot;
                next_slot += 1;
                push_tab_row(tab_id, false, slot);
            }
            RailEntry::SplitPair(pair_id) => {
                if let Some(pair) = controller.split_pair(pair_id) {
                    let primary_slot = next_slot;
                    next_slot += 1;
                    push_tab_row(pair.primary, true, primary_slot);
                    let secondary_slot = next_slot;
                    next_slot += 1;
                    push_tab_row(pair.secondary, true, secondary_slot);
                }
            }
        }
    }

    let has_pins_or_folders = !pin_rows.is_empty() || !folder_rows.is_empty();
    let theme_accent = theme.accent;
    let theme_bg = theme.background;
    let theme_danger = theme.danger;
    let theme_muted = theme.muted;
    let theme_mono = theme.font_mono.clone();

    let lead_slot = move |slot: usize,
                          favicon: Option<&Arc<Image>>,
                          url: &str,
                          is_pin: bool,
                          is_active: bool,
                          is_private: bool,
                          is_loading: bool,
                          crashed: bool,
                          insecure: bool| {
        let show_badge = ctrl_hints_visible && slot <= 9;
        let icon_color = if crashed || insecure {
            theme_danger
        } else if is_active {
            theme_accent
        } else {
            theme_muted
        };
        div()
            .flex_none()
            .w(px(16.))
            .h(px(16.))
            .flex()
            .items_center()
            .justify_center()
            .map(|box_el| {
                if show_badge {
                    box_el
                        .rounded(px(3.))
                        .bg(rgb(theme_accent))
                        .font_family(theme_mono.clone())
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme_bg))
                        .child(slot.to_string())
                } else if crashed || insecure {
                    box_el.child(icon_svg(Icon::Alert, 15., theme_danger))
                } else if is_loading && favicon.is_none() {
                    box_el.child(icon_svg(Icon::Reload, 14., theme_accent))
                } else if favicon.is_some() {
                    box_el.child(render_site_favicon(
                        favicon, url, 16., icon_color, is_private,
                    ))
                } else if is_pin {
                    box_el.child(icon_svg(Icon::Pin, 14., icon_color))
                } else {
                    box_el.child(render_site_favicon(None, url, 15., icon_color, is_private))
                }
            })
    };

    let active_pill = move |is_active: bool| {
        div()
            .flex_none()
            .w(px(2.))
            .h(px(14.))
            .rounded(px(1.))
            .when(is_active, |el| el.bg(rgb(theme_accent)))
    };

    let rail_list = div()
        .id("rail-tab-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(2.))
        // Optional pins & folders section at top — omits empty headers & dividers when unpinned.
        .when(has_pins_or_folders, |list| {
            list.children(folder_rows.into_iter().map(|folder| {
                let indent = px(f32::from(folder.depth) * 10.);
                let folder_id = folder.folder_id;
                div()
                    .id(("rail-folder", folder.slot))
                    .role(Role::Button)
                    .aria_label(format!("Folder: {}", folder.name))
                    .h(px(30.))
                    .pl(px(6.) + indent)
                    .pr(px(6.))
                    .rounded(px(5.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .text_color(rgb(theme.muted))
                    .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_folder_collapsed(folder_id, cx);
                    }))
                    .child(icon_svg(
                        if folder.collapsed {
                            Icon::ChevronRight
                        } else {
                            Icon::ChevronDown
                        },
                        12.,
                        theme.muted,
                    ))
                    .child(icon_svg(Icon::Folder, 14., theme.muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(theme.text_ui()))
                            .font_weight(FontWeight::MEDIUM)
                            .child(folder.name),
                    )
            }))
            .children(pin_rows.into_iter().map(|row| {
                let PinRow {
                    slot,
                    pin_id,
                    view_id,
                    url,
                    favicon,
                    label,
                    is_active,
                    is_cold,
                    audible,
                    muted,
                } = row;
                let mute_tip = if muted { "Unmute tab" } else { "Mute tab" };
                div()
                    .id(("rail-pin", slot))
                    .role(Role::Button)
                    .aria_label(format!("Pinned: {label}"))
                    .h(px(30.))
                    .px(px(5.))
                    .rounded(px(5.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .when(is_active, |r| r.bg(rgb(theme.selection)))
                    .text_color(rgb(if is_active {
                        theme.foreground
                    } else if is_cold {
                        theme.muted
                    } else {
                        theme.secondary
                    }))
                    .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.open_pin_context_menu(
                                pin_id,
                                f32::from(event.position.x),
                                f32::from(event.position.y),
                                window,
                                cx,
                            );
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_pin(pin_id, window, cx);
                    }))
                    .child(active_pill(is_active))
                    .child(lead_slot(
                        slot,
                        favicon.as_ref(),
                        &url,
                        true,
                        is_active,
                        false,
                        false,
                        false,
                        false,
                    ))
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
                            let color = if muted { theme.muted } else { theme.accent };
                            row.child(
                                div()
                                    .id(("rail-pin-mute", slot))
                                    .role(Role::Button)
                                    .aria_label(mute_tip)
                                    .flex_none()
                                    .w(px(18.))
                                    .h(px(18.))
                                    .rounded(px(4.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|s| s.bg(rgb(theme.background)))
                                    .tooltip(keybind_tooltip(mute_tip, Some("Alt ⇧ M"), theme))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_view_mute(vid, cx);
                                    }))
                                    .child(icon_svg(
                                        if muted {
                                            Icon::VolumeMuted
                                        } else {
                                            Icon::VolumeOn
                                        },
                                        13.,
                                        color,
                                    )),
                            )
                        },
                    )
            }))
            .child(
                div()
                    .h(px(1.))
                    .mx(px(6.))
                    .my(px(4.))
                    .bg(rgb(theme.hairline)),
            )
        })
        // Unlabelled ordered open-tab list driven directly by `BrowserState`.
        .children(tab_rows.into_iter().map(|row| {
            let TabRow {
                slot,
                tab_id,
                view_id,
                url,
                favicon,
                label,
                is_active,
                is_split_member,
                is_private,
                is_loading,
                crashed,
                insecure,
                is_cold,
                audible,
                muted,
            } = row;
            let row_group: SharedString = format!("rail-tab-row-{slot}").into();
            let close_group = row_group.clone();
            let mute_tip = if muted { "Unmute tab" } else { "Mute tab" };

            div()
                .id(("rail-tab", slot))
                .group(row_group)
                .role(Role::Button)
                .aria_label(label.clone())
                .h(px(30.))
                .px(px(5.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .when(is_active, |r| r.bg(rgb(theme.selection)))
                .text_color(rgb(if is_active {
                    theme.foreground
                } else if is_cold {
                    theme.muted
                } else {
                    theme.secondary
                }))
                .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.close_tab_by_id(tab_id, window, cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_tab_context_menu(
                            tab_id,
                            f32::from(event.position.x),
                            f32::from(event.position.y),
                            window,
                            cx,
                        );
                    }),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.activate_tab_by_id(tab_id, window, cx);
                }))
                .child(active_pill(is_active))
                .child(lead_slot(
                    slot,
                    favicon.as_ref(),
                    &url,
                    false,
                    is_active,
                    is_private,
                    is_loading,
                    crashed,
                    insecure,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when(is_active, |t| t.font_weight(FontWeight::MEDIUM))
                        .child(label),
                )
                .when(is_split_member, |row| {
                    row.child(
                        div()
                            .id(("rail-tab-split", slot))
                            .flex_none()
                            .tooltip(keybind_tooltip("Split pane", None, theme))
                            .child(icon_svg(
                                Icon::SplitView,
                                12.,
                                if is_active { theme.accent } else { theme.muted },
                            )),
                    )
                })
                .when_some(
                    (audible || muted).then_some(view_id).flatten(),
                    |row, vid| {
                        let color = if muted { theme.muted } else { theme.accent };
                        row.child(
                            div()
                                .id(("rail-tab-mute", slot))
                                .role(Role::Button)
                                .aria_label(mute_tip)
                                .flex_none()
                                .w(px(18.))
                                .h(px(18.))
                                .rounded(px(4.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(rgb(theme.background)))
                                .tooltip(keybind_tooltip(mute_tip, Some("Alt ⇧ M"), theme))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_view_mute(vid, cx);
                                }))
                                .child(icon_svg(
                                    if muted {
                                        Icon::VolumeMuted
                                    } else {
                                        Icon::VolumeOn
                                    },
                                    13.,
                                    color,
                                )),
                        )
                    },
                )
                .child(
                    // Reserved 18 px close slot: visible on row hover or active tab (zero layout shift).
                    div()
                        .id(("rail-tab-close", slot))
                        .role(Role::Button)
                        .aria_label("Close tab")
                        .flex_none()
                        .w(px(18.))
                        .h(px(18.))
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(!is_active, |el| {
                            el.opacity(0.).group_hover(close_group, |s| s.opacity(1.))
                        })
                        .hover(|s| s.bg(rgb(theme.background)))
                        .tooltip(keybind_tooltip("Close tab", Some("Ctrl W"), theme))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_tab_by_id(tab_id, window, cx);
                        }))
                        .child(icon_svg(Icon::Close, 12., theme.muted)),
                )
        }))
        // Centered `+` directly underneath the open tabs (opens Arc-style Ctrl+T Command Palette).
        .child(
            div()
                .id("rail-new-tab")
                .role(Role::Button)
                .aria_label("New tab")
                .w_full()
                .h(px(28.))
                .mt(px(4.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .tooltip(keybind_tooltip("New tab", Some("Ctrl T"), theme))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_command_palette(true, window, cx);
                }))
                .child(icon_svg(Icon::Plus, 15., theme.muted)),
        );

    let archive_active = active_overlay == Some(OverlayKind::Archive);
    let overview_active = active_overlay == Some(OverlayKind::TabOverview);
    let shortcuts_active = active_overlay == Some(OverlayKind::ShortcutGuide);
    let workspace_dropdown_open = active_overlay == Some(OverlayKind::WorkspaceDropdown);

    let footer = div()
        .id("rail-footer")
        .flex_none()
        .pt(px(6.))
        .mt(px(4.))
        .border_t_1()
        .border_color(rgb(theme.hairline))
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
                .text_size(px(theme.text_meta()))
                .when(archive_active, |b| b.bg(rgb(theme.selection)))
                .text_color(rgb(if archive_active {
                    theme.accent
                } else {
                    theme.muted
                }))
                .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                .tooltip(keybind_tooltip("Archive", Some("Ctrl H"), theme))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_overlay(OverlayKind::Archive, window, cx);
                }))
                .child(icon_svg(
                    Icon::History,
                    14.,
                    if archive_active {
                        theme.accent
                    } else {
                        theme.muted
                    },
                ))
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
                .text_size(px(theme.text_meta()))
                .when(overview_active, |b| b.bg(rgb(theme.selection)))
                .text_color(rgb(if overview_active {
                    theme.accent
                } else {
                    theme.muted
                }))
                .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                .tooltip(keybind_tooltip("Tab overview", Some("Ctrl ⇧ A"), theme))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_overlay(OverlayKind::TabOverview, window, cx);
                }))
                .child(icon_svg(
                    Icon::Overview,
                    14.,
                    if overview_active {
                        theme.accent
                    } else {
                        theme.muted
                    },
                ))
                .child("Overview"),
        )
        .child(
            div()
                .id("footer-shortcuts")
                .role(Role::Button)
                .aria_label("Keyboard shortcuts")
                .flex_none()
                .w(px(26.))
                .h(px(26.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(shortcuts_active, |b| b.bg(rgb(theme.selection)))
                .hover(move |s| s.bg(rgb(hover_bg)))
                .tooltip(keybind_tooltip("Shortcuts", Some("Ctrl ?"), theme))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_overlay(OverlayKind::ShortcutGuide, window, cx);
                }))
                .child(icon_svg(
                    Icon::Keyboard,
                    15.,
                    if shortcuts_active {
                        theme.accent
                    } else {
                        theme.muted
                    },
                )),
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
            theme.border
        } else {
            theme.hairline
        }))
        .text_size(px(theme.text_ui()))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.mark_focus_in_left_rail(cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                this.open_tab_bar_context_menu(
                    f32::from(event.position.x),
                    f32::from(event.position.y),
                    window,
                    cx,
                );
            }),
        )
        .when(is_overlay, |rail| {
            rail.absolute()
                .top_0()
                .left_0()
                .bottom_0()
                .occlude()
                .shadow(theme.card_shadow())
                .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        })
        .when(
            workspace_placement == WorkspaceSwitcherPlacement::RailTop,
            |rail| {
                rail.child(render_workspace_head(
                    &workspace_label,
                    is_private_workspace,
                    open_tab_count,
                    workspace_dropdown_open,
                    true,
                    theme,
                    cx,
                ))
            },
        )
        .child(rail_list)
        .when(is_private_workspace, |rail| {
            rail.child(
                div()
                    .id("rail-private-banner")
                    .flex_none()
                    .mt(px(4.))
                    .px(px(8.))
                    .py(px(5.))
                    .rounded(px(5.))
                    .bg(rgb(theme.background))
                    .border_1()
                    .border_color(rgb(theme.hairline))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(icon_svg(Icon::PrivateMask, 13., theme.accent))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(theme.muted))
                                    .child("Ephemeral"),
                            ),
                    )
                    .child(
                        div()
                            .id("rail-end-private")
                            .role(Role::Button)
                            .aria_label("End Private session")
                            .flex_none()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .text_size(px(theme.text_meta()))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.danger))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .tooltip(keybind_tooltip(
                                "Close all private tabs & purge session",
                                None,
                                theme,
                            ))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.end_private_workspace(window, cx);
                            }))
                            .child("End"),
                    ),
            )
        })
        .when(
            workspace_placement == WorkspaceSwitcherPlacement::RailBottom,
            |rail| {
                rail.child(render_workspace_head(
                    &workspace_label,
                    is_private_workspace,
                    open_tab_count,
                    workspace_dropdown_open,
                    false,
                    theme,
                    cx,
                ))
            },
        )
        .child(footer)
}

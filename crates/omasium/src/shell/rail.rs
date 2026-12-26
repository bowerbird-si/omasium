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
    AnyElement, Context, Entity, FocusHandle, FontWeight, Image, KeyDownEvent, MouseButton,
    MouseDownEvent, Render, Role, SharedString, Window, div, prelude::*, px, rgb,
};
use gpui_base::input::{Input as RailInput, InputState};
use omasium_core::{FolderId, FolderKind, PinId, RailEntry, TabId, TabLifecycleTier};
use omasium_engine::ViewId;

use crate::{AgentTabBadge, Shell, Theme};

use super::cef_engine::{RailDropTarget, ShellController};
use super::icons::{Icon, icon_svg, keybind_tooltip, render_site_favicon, workspace_icon};
use super::layout::{PanelPresentation, WorkspaceSwitcherPlacement};
use super::origin::{classify_origin, tab_display_label};
use super::views::{OverlayKind, RailFolderPrompt};

/// Payload carried while dragging a tab or pin in the left rail.
#[derive(Clone, Debug)]
pub enum RailDragItem {
    Tab {
        source: omasium_core::WindowId,
        tab_id: TabId,
        label: String,
        bg: u32,
        fg: u32,
        border: u32,
        accent: u32,
    },
    Pin {
        pin_id: PinId,
        label: String,
        bg: u32,
        fg: u32,
        border: u32,
        accent: u32,
    },
}

struct RailDragGhost {
    label: String,
    is_pin: bool,
    bg: u32,
    fg: u32,
    border: u32,
    accent: u32,
}

impl Render for RailDragGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(10.))
            .py(px(5.))
            .max_w(px(210.))
            .rounded(px(6.))
            .bg(rgb(self.bg))
            .border_1()
            .border_color(rgb(self.border))
            .flex()
            .items_center()
            .gap(px(6.))
            .child(icon_svg(
                if self.is_pin { Icon::Pin } else { Icon::Globe },
                12.,
                self.accent,
            ))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(self.fg))
                    .child(self.label.clone()),
            )
    }
}

fn spawn_rail_drag_ghost(
    item: &RailDragItem,
    _offset: gpui::Point<gpui::Pixels>,
    _window: &mut Window,
    cx: &mut gpui::App,
) -> Entity<RailDragGhost> {
    let (label, is_pin, bg, fg, border, accent) = match item {
        RailDragItem::Tab {
            label,
            bg,
            fg,
            border,
            accent,
            ..
        } => (label.clone(), false, *bg, *fg, *border, *accent),
        RailDragItem::Pin {
            label,
            bg,
            fg,
            border,
            accent,
            ..
        } => (label.clone(), true, *bg, *fg, *border, *accent),
    };
    cx.new(move |_| RailDragGhost {
        label,
        is_pin,
        bg,
        fg,
        border,
        accent,
    })
}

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
    agent_control: Option<AgentTabBadge>,
}

struct FolderBlock {
    slot: usize,
    folder_id: FolderId,
    name: String,
    kind: FolderKind,
    collapsed: bool,
    contains_active: bool,
    item_count: usize,
    pins: Vec<PinRow>,
    tabs: Vec<TabRow>,
    children: Vec<FolderBlock>,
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
    is_frozen: bool,
    is_hibernated: bool,
    audible: bool,
    muted: bool,
    agent_control: Option<AgentTabBadge>,
}

#[allow(clippy::too_many_arguments)]
fn render_workspace_head(
    workspace_label: &str,
    workspace_icon_key: Option<&str>,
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
        workspace_icon(workspace_icon_key)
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
    rail_width: f32,
    workspace_placement: WorkspaceSwitcherPlacement,
    rail_focus: &FocusHandle,
    ctrl_hints_visible: bool,
    active_overlay: Option<OverlayKind>,
    rail_folder_prompt: Option<&RailFolderPrompt>,
    rail_folder_error: Option<&str>,
    rail_folder_input: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let active_tab_id = controller.active_tab_id();
    let is_private_workspace = controller.is_private_workspace_active();
    let entries = controller.rail_entries();
    let workspace_label = controller.workspace_chip_label();
    let workspace_icon_key = controller.active_workspace_icon();
    let open_tab_count = controller.tab_count();
    let hover_bg = theme.hover_fill();

    let mut pin_rows: Vec<PinRow> = Vec::new();
    let mut pinned_folder_blocks: Vec<FolderBlock> = Vec::new();
    let mut tab_folder_blocks: Vec<FolderBlock> = Vec::new();
    let mut tab_rows: Vec<TabRow> = Vec::new();
    let mut next_slot = 1usize;
    let mut nested_uid = 10_000usize;

    let build_tab_row = |tab_id: TabId, is_split_member: bool, slot: usize| -> Option<TabRow> {
        let tab = controller.tab(tab_id)?;
        let is_active = active_tab_id == Some(tab_id);
        let label = tab_display_label(&tab.title, &tab.current_url);
        let origin = classify_origin(&tab.current_url);
        let insecure = origin.is_insecure_warning();
        let audio = tab
            .view_id
            .map(|vid| controller.view_audio_state(vid))
            .unwrap_or_default();
        let favicon = shell.favicon_for_tab(tab.view_id, &tab.current_url, tab.profile_id);
        let tier = tab.tier();
        Some(TabRow {
            slot,
            tab_id,
            view_id: tab.view_id,
            url: tab.current_url.clone(),
            favicon,
            label,
            is_active,
            is_split_member: is_split_member || tab.split_pair_id.is_some(),
            is_private: tab.is_private,
            is_loading: tab.is_loading,
            crashed: tab.crashed,
            insecure,
            is_cold: tab.view_id.is_none(),
            is_frozen: tier == TabLifecycleTier::T3Frozen,
            is_hibernated: tier == TabLifecycleTier::T4Hibernated,
            audible: audio.audible,
            muted: audio.muted,
            agent_control: shell.agent_tab_badge(tab_id),
        })
    };

    let build_pin_row = |pin_id: PinId, slot: usize| -> Option<PinRow> {
        let pin = controller.pin(pin_id)?;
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
        let favicon = shell.favicon_for_tab(view_id, &pin.current_url, pin.profile_id);
        Some(PinRow {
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
            agent_control: pin.tab_id.and_then(|tid| shell.agent_tab_badge(tid)),
        })
    };

    #[allow(clippy::too_many_arguments)]
    fn build_folder_block(
        controller: &ShellController,
        folder_id: FolderId,
        slot: usize,
        contains_active: bool,
        item_count: usize,
        nested_uid: &mut usize,
        build_pin_row: &impl Fn(PinId, usize) -> Option<PinRow>,
        build_tab_row: &impl Fn(TabId, bool, usize) -> Option<TabRow>,
    ) -> Option<FolderBlock> {
        let folder = controller.folder(folder_id)?;
        let mut pins = Vec::new();
        let mut tabs = Vec::new();
        let mut children = Vec::new();
        if !folder.collapsed {
            for &pid in &folder.pins {
                *nested_uid += 1;
                if let Some(row) = build_pin_row(pid, *nested_uid) {
                    pins.push(row);
                }
            }
            for &tid in &folder.tabs {
                *nested_uid += 1;
                if let Some(row) = build_tab_row(tid, false, *nested_uid) {
                    tabs.push(row);
                }
            }
            for &cid in &folder.child_folders {
                *nested_uid += 1;
                let c_slot = *nested_uid;
                let c_active = controller
                    .state()
                    .folder_contains_active_tab(controller.window_id(), cid);
                let c_count = controller
                    .folder(cid)
                    .map_or(0, |f| f.pins.len() + f.tabs.len());
                if let Some(child_block) = build_folder_block(
                    controller,
                    cid,
                    c_slot,
                    c_active,
                    c_count,
                    nested_uid,
                    build_pin_row,
                    build_tab_row,
                ) {
                    children.push(child_block);
                }
            }
        }
        Some(FolderBlock {
            slot,
            folder_id,
            name: folder.title.clone(),
            kind: folder.kind,
            collapsed: folder.collapsed,
            contains_active,
            item_count,
            pins,
            tabs,
            children,
        })
    }

    for entry in entries {
        match entry {
            RailEntry::Pin(pin_id) => {
                let slot = next_slot;
                next_slot += 1;
                if let Some(row) = build_pin_row(pin_id, slot) {
                    pin_rows.push(row);
                }
            }
            RailEntry::Folder {
                folder_id,
                contains_active,
                item_count,
                ..
            } => {
                let slot = next_slot;
                next_slot += 1;
                if let Some(block) = build_folder_block(
                    controller,
                    folder_id,
                    slot,
                    contains_active,
                    item_count,
                    &mut nested_uid,
                    &build_pin_row,
                    &build_tab_row,
                ) {
                    if block.kind == FolderKind::Dynamic {
                        tab_folder_blocks.push(block);
                    } else {
                        pinned_folder_blocks.push(block);
                    }
                }
            }
            RailEntry::Tab(tab_id) => {
                let slot = next_slot;
                next_slot += 1;
                if let Some(row) = build_tab_row(tab_id, false, slot) {
                    tab_rows.push(row);
                }
            }
            RailEntry::SplitPair(pair_id) => {
                if let Some(pair) = controller.split_pair(pair_id) {
                    let primary_slot = next_slot;
                    next_slot += 1;
                    if let Some(row) = build_tab_row(pair.primary, true, primary_slot) {
                        tab_rows.push(row);
                    }
                    let secondary_slot = next_slot;
                    next_slot += 1;
                    if let Some(row) = build_tab_row(pair.secondary, true, secondary_slot) {
                        tab_rows.push(row);
                    }
                }
            }
        }
    }

    let has_pinned_section = !pin_rows.is_empty() || !pinned_folder_blocks.is_empty();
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

    let agent_accent_color = theme.agent_accent();
    let agent_wash_color = theme.agent_wash();
    let agent_border_color = theme.agent_border();
    let theme_warning = theme.warning;

    let active_pill = move |is_active: bool, agent_control: Option<&AgentTabBadge>| {
        if let Some(badge) = agent_control {
            let pill_color = if badge.paused {
                theme_warning
            } else {
                agent_accent_color
            };
            div()
                .flex_none()
                .w(px(3.))
                .h(px(16.))
                .rounded(px(1.5))
                .bg(rgb(pill_color))
        } else {
            div()
                .flex_none()
                .w(px(2.))
                .h(px(14.))
                .rounded(px(1.))
                .when(is_active, |el| el.bg(rgb(theme_accent)))
        }
    };

    let render_agent_badge =
        |id_prefix: &'static str, slot: usize, badge: &AgentTabBadge, is_active: bool| {
            let accent = if badge.paused {
                theme_warning
            } else {
                agent_accent_color
            };
            let bg = Theme::mix_rgb(
                theme.background,
                accent,
                if theme.is_light() { 0.18 } else { 0.24 },
            );
            let status_desc = if badge.paused {
                format!("Agent paused ({}) · You have control", badge.client_label)
            } else if badge.working && !is_active {
                format!(
                    "Agent working in background ({}) · Click to inspect",
                    badge.client_label
                )
            } else if badge.working {
                format!("Agent working on this tab ({})", badge.client_label)
            } else if !is_active {
                format!("Agent-controlled background tab ({})", badge.client_label)
            } else {
                format!("Agent-controlled tab ({})", badge.client_label)
            };
            let short_label = if badge.paused {
                "PAUSED"
            } else if badge.working {
                "AI·"
            } else {
                "AI"
            };
            div()
                .id((id_prefix, slot))
                .flex_none()
                .h(px(17.))
                .px(px(4.5))
                .rounded(px(999.))
                .bg(rgb(bg))
                .border_1()
                .border_color(rgb(accent))
                .flex()
                .items_center()
                .gap(px(2.5))
                .tooltip(keybind_tooltip(status_desc, None, theme))
                .child(icon_svg(Icon::Spark, 10., accent))
                .child(
                    div()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(9.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(accent))
                        .child(short_label),
                )
        };

    let render_pin_row = |row: PinRow| -> AnyElement {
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
            agent_control,
        } = row;
        let has_agent = agent_control.is_some();
        let agent_paused = agent_control.as_ref().is_some_and(|b| b.paused);
        let mute_tip = if muted { "Unmute tab" } else { "Mute tab" };
        let drag_pin = RailDragItem::Pin {
            pin_id,
            label: label.clone(),
            bg: theme.field,
            fg: theme.foreground,
            border: theme.accent,
            accent: theme.accent,
        };
        let drag_accent = theme.accent;
        let drag_wash = theme.wash;
        div()
            .id(("rail-pin", slot))
            .role(Role::Button)
            .aria_label(if let Some(ref b) = agent_control {
                format!("Pinned: {label} (Agent controlled by {})", b.client_label)
            } else {
                format!("Pinned: {label}")
            })
            .h(px(30.))
            .px(px(5.))
            .rounded(px(5.))
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .when(is_active, |r| r.bg(rgb(theme.selection)))
            .when(!is_active && has_agent, |r| r.bg(rgb(agent_wash_color)))
            .when(has_agent, |r| {
                r.border_1().border_color(rgb(if agent_paused {
                    theme_warning
                } else if is_active {
                    agent_accent_color
                } else {
                    agent_border_color
                }))
            })
            .text_color(rgb(if is_active || has_agent {
                theme.foreground
            } else if is_cold {
                theme.muted
            } else {
                theme.secondary
            }))
            .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
            .on_drag(drag_pin, spawn_rail_drag_ghost)
            .drag_over::<RailDragItem>(move |style, _, _, _| {
                style
                    .bg(rgb(drag_wash))
                    .border_t_2()
                    .border_color(rgb(drag_accent))
            })
            .on_drop(cx.listener(move |this, item: &RailDragItem, window, cx| {
                this.handle_rail_drop(item, RailDropTarget::PinnedZone, window, cx);
            }))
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
            .child(active_pill(is_active, agent_control.as_ref()))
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
                    .when(is_active || has_agent, |t| {
                        t.font_weight(FontWeight::MEDIUM)
                    })
                    .child(label),
            )
            .when_some(agent_control.as_ref(), |row, badge| {
                row.child(render_agent_badge("rail-pin-agent", slot, badge, is_active))
            })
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
            .into_any_element()
    };

    let render_tab_row = |row: TabRow| -> AnyElement {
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
            is_frozen,
            is_hibernated,
            audible,
            muted,
            agent_control,
        } = row;
        let has_agent = agent_control.is_some();
        let agent_paused = agent_control.as_ref().is_some_and(|b| b.paused);
        let row_group: SharedString = format!("rail-tab-row-{slot}").into();
        let close_group = row_group.clone();
        let mute_tip = if muted { "Unmute tab" } else { "Mute tab" };
        let drag_tab = RailDragItem::Tab {
            source: controller.window_id(),
            tab_id,
            label: label.clone(),
            bg: theme.field,
            fg: theme.foreground,
            border: theme.accent,
            accent: theme.accent,
        };
        let drag_accent = theme.accent;
        let drag_wash = theme.wash;

        div()
            .id(("rail-tab", slot))
            .group(row_group)
            .role(Role::Button)
            .aria_label(if let Some(ref b) = agent_control {
                format!("{label} (Agent controlled by {})", b.client_label)
            } else {
                label.clone()
            })
            .h(px(30.))
            .px(px(5.))
            .rounded(px(5.))
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .when(is_active, |r| r.bg(rgb(theme.selection)))
            .when(!is_active && has_agent, |r| r.bg(rgb(agent_wash_color)))
            .when(has_agent, |r| {
                r.border_1().border_color(rgb(if agent_paused {
                    theme_warning
                } else if is_active {
                    agent_accent_color
                } else {
                    agent_border_color
                }))
            })
            .text_color(rgb(if is_active || has_agent {
                theme.foreground
            } else if is_cold || is_frozen || is_hibernated {
                theme.muted
            } else {
                theme.secondary
            }))
            .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
            .on_drag(drag_tab, spawn_rail_drag_ghost)
            .drag_over::<RailDragItem>(move |style, _, _, _| {
                style
                    .bg(rgb(drag_wash))
                    .border_t_2()
                    .border_color(rgb(drag_accent))
            })
            .on_drop(cx.listener(move |this, item: &RailDragItem, window, cx| {
                this.handle_rail_drop(item, RailDropTarget::BeforeTab(tab_id), window, cx);
            }))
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
            .child(active_pill(is_active, agent_control.as_ref()))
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
                    .when(is_active || has_agent, |t| {
                        t.font_weight(FontWeight::MEDIUM)
                    })
                    .child(label),
            )
            .when_some(agent_control.as_ref(), |row, badge| {
                row.child(render_agent_badge("rail-tab-agent", slot, badge, is_active))
            })
            .when(
                !is_active && !has_agent && (is_frozen || is_hibernated),
                |row| {
                    let tip = if is_frozen {
                        "Frozen to save RAM · click to wake instantly"
                    } else {
                        "Hibernated to save RAM · click to restore"
                    };
                    row.child(
                        div()
                            .id(("rail-tab-snoozed", slot))
                            .flex_none()
                            .tooltip(keybind_tooltip(tip, None, theme))
                            .child(icon_svg(Icon::Moon, 11., theme.muted)),
                    )
                },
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
            .into_any_element()
    };

    #[allow(clippy::too_many_arguments)]
    fn render_folder_block(
        folder: FolderBlock,
        hover_bg: u32,
        theme: &Theme,
        cx: &Context<Shell>,
        render_pin_row: &impl Fn(PinRow) -> AnyElement,
        render_tab_row: &impl Fn(TabRow) -> AnyElement,
    ) -> AnyElement {
        let folder_id = folder.folder_id;
        let is_pinned = folder.kind == FolderKind::Pinned;
        let show_active_dot = folder.collapsed && folder.contains_active;
        let folder_group: SharedString = format!("rail-folder-grp-{}", folder.slot).into();
        let pin_btn_group = folder_group.clone();
        let has_children =
            !folder.pins.is_empty() || !folder.tabs.is_empty() || !folder.children.is_empty();

        let folder_drag_accent = theme.accent;
        let folder_drag_wash = theme.wash;
        let header = div()
            .id(("rail-folder", folder.slot))
            .group(folder_group)
            .role(Role::Button)
            .aria_label(format!("Folder: {}", folder.name))
            .h(px(30.))
            .pl(px(5.))
            .pr(px(5.))
            .rounded(px(5.))
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .when(show_active_dot, |el| el.bg(rgb(theme.wash)))
            .text_color(rgb(if show_active_dot {
                theme.foreground
            } else {
                theme.secondary
            }))
            .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
            .drag_over::<RailDragItem>(move |style, _, _, _| {
                style
                    .bg(rgb(folder_drag_wash))
                    .border_1()
                    .border_color(rgb(folder_drag_accent))
            })
            .on_drop(cx.listener(move |this, item: &RailDragItem, window, cx| {
                this.handle_rail_drop(item, RailDropTarget::IntoFolder(folder_id), window, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_folder_context_menu(
                        folder_id,
                        f32::from(event.position.x),
                        f32::from(event.position.y),
                        window,
                        cx,
                    );
                }),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_folder_collapsed(folder_id, cx);
            }))
            .child(
                div()
                    .flex_none()
                    .w(px(2.))
                    .h(px(14.))
                    .rounded(px(1.))
                    .when(show_active_dot, |el| el.bg(rgb(theme.accent))),
            )
            .child(icon_svg(
                if folder.collapsed {
                    Icon::ChevronRight
                } else {
                    Icon::ChevronDown
                },
                11.,
                theme.muted,
            ))
            .child(icon_svg(
                Icon::Folder,
                14.,
                if is_pinned || show_active_dot {
                    theme.accent
                } else {
                    theme.muted
                },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(theme.text_ui()))
                    .font_weight(FontWeight::MEDIUM)
                    .child(folder.name),
            )
            .child(
                // Quick pin / unpin button: always subtly visible on Pinned folders, appears on hover for Tab folders.
                div()
                    .id(("rail-folder-pin", folder.slot))
                    .role(Role::Button)
                    .aria_label(if is_pinned {
                        "Unpin folder"
                    } else {
                        "Pin folder"
                    })
                    .flex_none()
                    .w(px(18.))
                    .h(px(18.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(!is_pinned, |el| {
                        el.opacity(0.).group_hover(pin_btn_group, |s| s.opacity(1.))
                    })
                    .hover(|s| s.bg(rgb(theme.background)))
                    .tooltip(keybind_tooltip(
                        if is_pinned {
                            "Unpin folder"
                        } else {
                            "Pin folder"
                        },
                        None,
                        theme,
                    ))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_folder_pinned(folder_id, !is_pinned, cx);
                    }))
                    .child(icon_svg(
                        Icon::Pin,
                        11.,
                        if is_pinned { theme.accent } else { theme.muted },
                    )),
            )
            .when(folder.item_count > 0, |row| {
                row.child(
                    div()
                        .flex_none()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(10.))
                        .text_color(rgb(theme.muted))
                        .child(folder.item_count.to_string()),
                )
            });

        div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(header)
            .when(!folder.collapsed && has_children, |col| {
                col.child(
                    div()
                        .ml(px(11.))
                        .pl(px(6.))
                        .border_l_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .children(folder.pins.into_iter().map(render_pin_row))
                        .children(folder.tabs.into_iter().map(render_tab_row))
                        .children(folder.children.into_iter().map(|child| {
                            render_folder_block(
                                child,
                                hover_bg,
                                theme,
                                cx,
                                render_pin_row,
                                render_tab_row,
                            )
                        })),
                )
            })
            .into_any_element()
    }

    let folder_prompt_card = rail_folder_prompt.map(|prompt| {
        let heading = match prompt {
            RailFolderPrompt::Create {
                parent: Some(_), ..
            } => "New subfolder",
            RailFolderPrompt::Create { pinned: true, .. } => "New pinned folder",
            RailFolderPrompt::Create {
                attach_tab: Some(_),
                ..
            } => "Group tab in folder",
            RailFolderPrompt::Create { .. } => "New tab folder",
            RailFolderPrompt::Rename { .. } => "Rename folder",
        };
        let err_msg = rail_folder_error.map(str::to_owned);
        div()
            .id("rail-folder-prompt")
            .my(px(4.))
            .p(px(6.))
            .rounded(px(6.))
            .bg(rgb(theme.background))
            .border_1()
            .border_color(rgb(if err_msg.is_some() {
                theme.warning
            } else {
                theme.accent
            }))
            .flex()
            .flex_col()
            .gap(px(5.))
            .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.cancel_rail_folder_prompt(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .child(icon_svg(Icon::Folder, 12., theme.accent))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme.muted))
                                    .child(heading),
                            ),
                    )
                    .child(
                        div()
                            .id("rail-folder-prompt-cancel")
                            .role(Role::Button)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_rail_folder_prompt(window, cx);
                            }))
                            .child(icon_svg(Icon::Close, 11., theme.muted)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(24.))
                            .px(px(6.))
                            .rounded(px(4.))
                            .bg(rgb(theme.field))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .flex()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(RailInput::new(rail_folder_input)),
                            ),
                    )
                    .child(
                        div()
                            .id("rail-folder-prompt-submit")
                            .role(Role::Button)
                            .h(px(24.))
                            .px(px(7.))
                            .rounded(px(4.))
                            .bg(rgb(theme.selection))
                            .border_1()
                            .border_color(rgb(theme.accent))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.accent))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_rail_folder_prompt(window, cx);
                            }))
                            .child("Save"),
                    ),
            )
            .when_some(err_msg, |col, msg| {
                col.child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(theme.warning))
                        .child(msg),
                )
            })
    });

    let rail_list = div()
        .id("rail-tab-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(2.))
        // Pinned tabs & Pinned folders section at top — omits divider when empty.
        .when(has_pinned_section, |list| {
            list.children(pinned_folder_blocks.into_iter().map(|block| {
                render_folder_block(block, hover_bg, theme, cx, &render_pin_row, &render_tab_row)
            }))
            .children(pin_rows.into_iter().map(&render_pin_row))
            .child(
                div()
                    .h(px(1.))
                    .mx(px(6.))
                    .my(px(4.))
                    .bg(rgb(theme.hairline)),
            )
        })
        // Inline create/rename folder row when triggered.
        .when_some(folder_prompt_card, |list, card| list.child(card))
        // Unpinned tab-group folders (`FolderKind::Dynamic`) in the open-tabs section.
        .children(tab_folder_blocks.into_iter().map(|block| {
            render_folder_block(block, hover_bg, theme, cx, &render_pin_row, &render_tab_row)
        }))
        // Ungrouped ordered open-tab list driven directly by `BrowserState`.
        .children(tab_rows.into_iter().map(&render_tab_row))
        // Centered `+` directly underneath the open tabs + quiet new-folder icon beside it.
        // Also serves as a clean unfiled-open drop target for pulling tabs out of folders or pins.
        .child(
            div()
                .id("rail-open-drop-zone")
                .mt(px(4.))
                .rounded(px(5.))
                .drag_over::<RailDragItem>({
                    let accent = theme.accent;
                    let wash = theme.wash;
                    move |style, _, _, _| style.bg(rgb(wash)).border_t_2().border_color(rgb(accent))
                })
                .on_drop(cx.listener(|this, item: &RailDragItem, window, cx| {
                    this.handle_rail_drop(item, RailDropTarget::OpenUnfiledZone, window, cx);
                }))
                .flex()
                .items_center()
                .gap(px(3.))
                .child(
                    div()
                        .id("rail-new-tab")
                        .role(Role::Button)
                        .aria_label("New tab")
                        .flex_1()
                        .h(px(28.))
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
                )
                .when(!is_private_workspace, |row| {
                    row.child(
                        div()
                            .id("rail-new-folder")
                            .role(Role::Button)
                            .aria_label("New tab folder")
                            .flex_none()
                            .w(px(28.))
                            .h(px(28.))
                            .rounded(px(5.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .tooltip(keybind_tooltip("New tab folder", None, theme))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.begin_rail_folder_prompt(
                                    RailFolderPrompt::Create {
                                        parent: None,
                                        pinned: false,
                                        attach_tab: None,
                                    },
                                    "",
                                    window,
                                    cx,
                                );
                            }))
                            .child(icon_svg(Icon::Folder, 14., theme.muted)),
                    )
                }),
        );

    let archive_active = active_overlay == Some(OverlayKind::Archive);
    let overview_active = active_overlay == Some(OverlayKind::TabOverview);
    let settings_active = active_overlay == Some(OverlayKind::Settings);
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
                    Icon::Archive,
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
                .id("footer-settings")
                .role(Role::Button)
                .aria_label("Settings & Control Centre")
                .flex_none()
                .w(px(26.))
                .h(px(26.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(settings_active, |b| b.bg(rgb(theme.selection)))
                .hover(move |s| s.bg(rgb(hover_bg)))
                .tooltip(keybind_tooltip("Settings", Some("Ctrl ,"), theme))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_overlay(OverlayKind::Settings, window, cx);
                }))
                .child(icon_svg(
                    Icon::Settings,
                    15.,
                    if settings_active {
                        theme.accent
                    } else {
                        theme.muted
                    },
                )),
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
    let rail_content = div()
        .id("browser-rail-content")
        .flex_1()
        .min_w_0()
        .h_full()
        .flex()
        .flex_col()
        .px(px(6.))
        .py(px(6.))
        .when(
            workspace_placement == WorkspaceSwitcherPlacement::RailTop,
            |rail| {
                rail.child(render_workspace_head(
                    &workspace_label,
                    workspace_icon_key.as_deref(),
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
                    workspace_icon_key.as_deref(),
                    is_private_workspace,
                    open_tab_count,
                    workspace_dropdown_open,
                    false,
                    theme,
                    cx,
                ))
            },
        )
        .children(
            shell
                .drag_targets(cx)
                .into_iter()
                .enumerate()
                .map(|(i, (to, label))| {
                    let accent = theme.accent;
                    div()
                        .id(("drag-window", i))
                        .mx(px(7.))
                        .my(px(2.))
                        .px(px(8.))
                        .py(px(8.))
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.foreground))
                        .rounded(px(6.))
                        .bg(rgb(theme.field))
                        .truncate()
                        .child(format!("Move to {label}"))
                        .drag_over::<RailDragItem>(move |d, _, _, _| {
                            d.border_1().border_color(rgb(accent))
                        })
                        .on_drop(cx.listener(move |this, item: &RailDragItem, _, cx| {
                            if let RailDragItem::Tab { source, tab_id, .. } = item {
                                this.drop_between_windows(
                                    *tab_id,
                                    *source,
                                    to,
                                    RailDropTarget::OpenUnfiledZone,
                                    cx,
                                );
                            }
                        }))
                }),
        )
        .child(footer);

    let resize_handle = div()
        .id("left-rail-resize-handle")
        .w(px(4.))
        .h_full()
        .flex_none()
        .cursor_col_resize()
        .hover(|s| s.bg(rgb(theme.accent)))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                this.begin_left_rail_resize(
                    f32::from(event.position.x),
                    event.click_count,
                    window,
                    cx,
                );
            }),
        );

    div()
        .id("browser-rail")
        .track_focus(&rail_focus_handle)
        .w(px(rail_width))
        .h_full()
        .flex_none()
        .flex()
        .flex_row()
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
        .child(rail_content)
        .child(resize_handle)
}

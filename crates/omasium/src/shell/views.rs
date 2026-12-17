//! Browser-owned modal & floating overlays:
//! - Command / Search Palette (`Ctrl+K` / `Ctrl+Shift+P` / `⌕`) -> [`super::palette`]
//! - Accessible Page Details Dialog (`Ctrl+Shift+D` / Origin identity badge — preserves `a11y-smoke`)
//! - Private-window Reading List write confirmation sheet (Tier 2 decision sheet)
//! - Unified Full-Width Archive (`Ctrl+H` / `Ctrl+J` / `◷`) -> [`super::archive`]
//! - Workspace & Profile Switcher Dropdown (`Ctrl+Shift+J` / top-left workspace chip)
//! - Tab Overview Grid (`Ctrl+Shift+A` / `▦`)
//! - Frozen `Ctrl+Tab` MRU Switcher card -> [`super::switcher`]

use std::cell::Cell;

use gpui::accesskit::Action as A11yActionKind;
use gpui::{
    Context, Entity, FocusHandle, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, Role,
    ScrollHandle, div, point, prelude::*, px, rgb,
};
use gpui_base::input::InputState;
use omasium::Route;
use omasium::pointer::PointerButton;
use omasium_core::TabId;

use crate::{Shell, Theme};

pub use super::archive::ArchiveScope;
pub use super::switcher::render_mru_switcher;

use super::archive::{ArchiveEntry, render_archive_card};
use super::cef_engine::ShellController;
use super::layout::{TOP_BAR_HEIGHT, UltraNarrowSide};
use super::origin::{classify_origin, tab_display_label};
use super::palette::{PaletteItem, render_palette_card_with_scroll};

pub fn pointer_button(button: MouseButton) -> PointerButton {
    match button {
        MouseButton::Left => PointerButton::Left,
        MouseButton::Middle => PointerButton::Middle,
        MouseButton::Right => PointerButton::Right,
        MouseButton::Navigate(gpui::NavigationDirection::Back) => PointerButton::Back,
        MouseButton::Navigate(gpui::NavigationDirection::Forward) => PointerButton::Forward,
    }
}

/// Local fixture pages kept in exact order for `Ctrl+K` keyboard palette navigation
/// (`scripts/input-smoke`: Down, Down, Return -> `omasium://geometry/`).
pub fn palette_local_pages() -> [(&'static str, Route); 4] {
    [
        ("Journal", Route::Journal),
        ("Draft", Route::Draft),
        ("Geometry", Route::Geometry),
        ("Controls", Route::Controls),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKind {
    Palette,
    Dialog,
    PrivateReadingConsent,
    Archive,
    TabOverview,
    WorkspaceDropdown,
}

impl OverlayKind {
    /// True if this overlay sits at Tier 2 (Trusted decision sheet / modal dialog)
    /// of the explicit 8-tier Escape stack (`docs/right-panel.md` §5).
    #[must_use]
    pub const fn is_decision_sheet(self) -> bool {
        matches!(self, Self::Dialog | Self::PrivateReadingConsent)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ShellChromeState {
    pub fullscreen: bool,
    pub fullscreen_bar_revealed: bool,
    pub overlay: Option<OverlayKind>,
    pub archive_scope: ArchiveScope,
    pub palette_selected: usize,
    pub archive_selected: usize,
    pub workspace_selected: usize,
    pub peek_open: bool,
    pub ultra_narrow_active_side: UltraNarrowSide,
    pub toast_message: Option<String>,
    palette_scroll: ScrollHandle,
    palette_last_scrolled: Cell<Option<(usize, usize)>>,
}

impl PartialEq for ShellChromeState {
    fn eq(&self, other: &Self) -> bool {
        self.fullscreen == other.fullscreen
            && self.fullscreen_bar_revealed == other.fullscreen_bar_revealed
            && self.overlay == other.overlay
            && self.archive_scope == other.archive_scope
            && self.palette_selected == other.palette_selected
            && self.archive_selected == other.archive_selected
            && self.workspace_selected == other.workspace_selected
            && self.peek_open == other.peek_open
            && self.ultra_narrow_active_side == other.ultra_narrow_active_side
            && self.toast_message == other.toast_message
    }
}

impl Eq for ShellChromeState {}

impl ShellChromeState {
    pub fn open_overlay(&mut self, kind: OverlayKind) {
        self.overlay = Some(kind);
        self.palette_selected = 0;
        self.archive_selected = 0;
        self.workspace_selected = 0;
        self.palette_last_scrolled.set(None);
        self.palette_scroll.set_offset(point(px(0.), px(0.)));
    }

    pub fn step_palette(&mut self, reverse: bool, count: usize) {
        if count == 0 {
            self.palette_selected = 0;
            self.palette_last_scrolled.set(None);
            return;
        }
        let current = self.palette_selected.min(count - 1);
        self.palette_selected = (current + if reverse { count - 1 } else { 1 }) % count;
        self.palette_last_scrolled.set(None);
    }

    pub fn step_archive(&mut self, reverse: bool, count: usize) {
        if count == 0 {
            self.archive_selected = 0;
            return;
        }
        let current = self.archive_selected.min(count - 1);
        self.archive_selected = (current + if reverse { count - 1 } else { 1 }) % count;
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_overlay(
    kind: OverlayKind,
    chrome: &ShellChromeState,
    controller: &ShellController,
    palette_query: &str,
    palette_items: &[PaletteItem],
    palette_input: &Entity<InputState>,
    archive_entries: &[ArchiveEntry],
    archive_filter: &Entity<InputState>,
    committed_address: &str,
    document: u64,
    a11y_nodes: usize,
    dialog_close_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    // Workspace dropdown anchors cleanly top-left beneath the workspace chip, keeping page visible!
    if kind == OverlayKind::WorkspaceDropdown {
        return div()
            .id("browser-overlay-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                this.dismiss_overlay(Some(pointer_button(event.button)), window, cx);
            }))
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
            .on_mouse_move(|_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_pinch(|_, _, cx| cx.stop_propagation())
            .child(render_workspace_dropdown(controller, theme, cx));
    }

    let card = match kind {
        OverlayKind::Palette => render_palette_card_with_scroll(
            palette_query,
            palette_items,
            chrome.palette_selected,
            palette_input,
            &chrome.palette_scroll,
            &chrome.palette_last_scrolled,
            theme,
            cx,
        )
        .into_any_element(),
        OverlayKind::Dialog => render_dialog_card(
            committed_address,
            document,
            a11y_nodes,
            dialog_close_focus,
            theme,
            cx,
        )
        .into_any_element(),
        OverlayKind::PrivateReadingConsent => {
            render_private_reading_consent_card(committed_address, dialog_close_focus, theme, cx)
                .into_any_element()
        }
        OverlayKind::Archive => render_archive_card(
            chrome.archive_scope,
            archive_entries,
            chrome.archive_selected,
            archive_filter,
            theme,
            cx,
        )
        .into_any_element(),
        OverlayKind::TabOverview => render_overview_card(controller, theme, cx).into_any_element(),
        OverlayKind::WorkspaceDropdown => unreachable!("handled above"),
    };

    let top_anchored = kind == OverlayKind::Palette;

    div()
        .id("browser-overlay-backdrop")
        .absolute()
        .inset_0()
        .occlude()
        .bg(theme.scrim_warm())
        .flex()
        .justify_center()
        .px(px(14.))
        .when(top_anchored, |el| el.items_start().pt(px(96.)))
        .when(!top_anchored, |el| el.items_center())
        .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            this.dismiss_overlay(Some(pointer_button(event.button)), window, cx);
        }))
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
        .on_mouse_move(|_, _, cx| cx.stop_propagation())
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .on_pinch(|_, _, cx| cx.stop_propagation())
        .child(card)
}

fn modal_shell(
    id: &'static str,
    title: &'static str,
    width: f32,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(Role::Dialog)
        .aria_label(title)
        .a11y_synthetic_children(|builder| {
            builder.parent_node().set_modal();
        })
        .w(px(width))
        .max_w(px(width + 40.))
        .p(px(16.))
        .rounded(px(8.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.accent))
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
}

fn render_dialog_card(
    address: &str,
    document: u64,
    a11y_nodes: usize,
    dialog_close_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let origin = classify_origin(address);
    let dismiss_entity = cx.entity().downgrade();
    modal_shell("browser-dialog", "Page details", 420., theme)
        .child(
            div()
                .id("browser-overlay-heading")
                .role(Role::Heading)
                .aria_label("Page details")
                .text_size(px(theme.size + 3.))
                .font_weight(FontWeight::SEMIBOLD)
                .child("Page details"),
        )
        .child(
            div()
                .text_color(rgb(theme.secondary))
                .child("Page input is paused while this dialog is open."),
        )
        .child(div().text_color(rgb(theme.foreground)).child(format!(
            "{} {} · {}",
            origin.badge_glyph(),
            origin.security_label(),
            address
        )))
        .child(div().text_color(rgb(theme.secondary)).child(format!(
            "Document {document} · {a11y_nodes} accessible nodes"
        )))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .id("dialog-save-reading-list")
                        .role(Role::Button)
                        .aria_label("Save to Reading List")
                        .cursor_pointer()
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .text_color(rgb(theme.foreground))
                        .hover(|s| s.bg(rgb(theme.selection)))
                        .on_any_mouse_down(cx.listener(
                            |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                if event.button == MouseButton::Left {
                                    this.dismiss_overlay(
                                        Some(pointer_button(event.button)),
                                        window,
                                        cx,
                                    );
                                    this.save_active_to_reading_list(false, window, cx);
                                }
                            },
                        ))
                        .child("Save to Reading List"),
                )
                .child(
                    div()
                        .id("browser-dialog-close")
                        .role(Role::Button)
                        .aria_label("Close dialog")
                        .track_focus(dialog_close_focus)
                        .tab_stop(true)
                        .cursor_pointer()
                        .px(px(12.))
                        .py(px(6.))
                        .rounded(px(4.))
                        .bg(rgb(theme.accent))
                        .text_color(rgb(theme.background))
                        .on_any_mouse_down(cx.listener(
                            |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                this.dismiss_overlay(
                                    Some(pointer_button(event.button)),
                                    window,
                                    cx,
                                );
                            },
                        ))
                        .on_a11y_action(A11yActionKind::Click, move |_, window, cx| {
                            let _ = dismiss_entity
                                .update(cx, |this, cx| this.dismiss_overlay(None, window, cx));
                        })
                        .child("Close dialog"),
                ),
        )
}

fn render_private_reading_consent_card(
    address: &str,
    dialog_close_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    modal_shell(
        "private-reading-consent-dialog",
        "Save from Private window to disk?",
        440.,
        theme,
    )
    .child(
        div()
            .id("private-reading-consent-heading")
            .role(Role::Heading)
            .text_size(px(theme.size + 2.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(theme.sun))
            .child("Save from Private window to disk?"),
    )
    .child(
        div()
            .text_color(rgb(theme.secondary))
            .child("Saving to the local Reading List writes a plain .md file to disk. Profile and workspace metadata will be omitted."),
    )
    .child(
        div()
            .truncate()
            .text_size(px(11.))
            .text_color(rgb(theme.foreground))
            .child(address.to_owned()),
    )
    .child(
        div()
            .flex()
            .justify_end()
            .gap(px(8.))
            .child(
                div()
                    .id("private-rl-cancel")
                    .role(Role::Button)
                    .track_focus(dialog_close_focus)
                    .tab_stop(true)
                    .cursor_pointer()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(rgb(theme.border))
                    .text_color(rgb(theme.secondary))
                    .on_any_mouse_down(cx.listener(
                        |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.dismiss_overlay(
                                Some(pointer_button(event.button)),
                                window,
                                cx,
                            );
                        },
                    ))
                    .child("Cancel · Esc"),
            )
            .child(
                div()
                    .id("private-rl-confirm")
                    .role(Role::Button)
                    .cursor_pointer()
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .bg(rgb(theme.accent))
                    .text_color(rgb(theme.background))
                    .font_weight(FontWeight::SEMIBOLD)
                    .on_any_mouse_down(cx.listener(
                        |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            if event.button == MouseButton::Left {
                                this.dismiss_overlay(
                                    Some(pointer_button(event.button)),
                                    window,
                                    cx,
                                );
                                this.save_active_to_reading_list(true, window, cx);
                            }
                        },
                    ))
                    .child("Save .md to disk"),
            ),
    )
}

fn render_workspace_dropdown(
    controller: &ShellController,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let active_ws_id = controller
        .state()
        .window(controller.window_id())
        .and_then(|w| w.workspace_id);
    let active_profile = controller.active_profile_name();
    let workspaces: Vec<(String, String, bool)> = {
        let mut list = vec![(
            "Ordinary window".to_owned(),
            active_profile.clone(),
            active_ws_id.is_none(),
        )];
        for ws in controller.state().workspaces() {
            let prof = ws
                .assigned_profile_id
                .and_then(|pid| controller.state().profile(pid))
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "Main".to_owned());
            list.push((ws.name.clone(), prof, active_ws_id == Some(ws.id)));
        }
        list
    };

    div()
        .id("workspace-dropdown")
        .role(Role::Dialog)
        .aria_label("Switch workspace")
        .absolute()
        .top(px(TOP_BAR_HEIGHT + 4.))
        .left(px(36.))
        .w(px(270.))
        .p(px(10.))
        .rounded(px(7.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.accent))
        .flex()
        .flex_col()
        .gap(px(6.))
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            if event.keystroke.key == "escape" {
                this.dismiss_overlay(None, window, cx);
                cx.stop_propagation();
            }
        }))
        .child(
            div()
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme.secondary))
                .child("Workspaces & profiles"),
        )
        .children(
            workspaces
                .into_iter()
                .enumerate()
                .map(|(idx, (name, profile, current))| {
                    div()
                        .id(("ws-row", idx))
                        .role(Role::Button)
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(4.))
                        .bg(rgb(if current {
                            theme.selection
                        } else {
                            theme.background
                        }))
                        .hover(|s| s.bg(rgb(theme.selection)))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .w(px(12.))
                                        .text_color(rgb(theme.accent))
                                        .child(if current { "✓" } else { "" }),
                                )
                                .child(
                                    div()
                                        .text_color(rgb(theme.foreground))
                                        .when(current, |t| t.font_weight(FontWeight::SEMIBOLD))
                                        .child(name),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgb(theme.secondary))
                                .child(profile),
                        )
                }),
        )
        .child(
            div()
                .pt(px(6.))
                .border_t_1()
                .border_color(rgb(theme.border))
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(10.))
                .text_color(rgb(theme.secondary))
                .child(format!("Profile: {active_profile}"))
                .child("Esc dismiss"),
        )
}

fn render_overview_card(
    controller: &ShellController,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let active_id = controller.active_tab_id();
    let tabs: Vec<(usize, TabId, String, String, bool)> = controller
        .state()
        .window(controller.window_id())
        .map(|w| {
            w.tabs
                .iter()
                .enumerate()
                .filter_map(|(i, &tid)| {
                    let tab = controller.tab(tid)?;
                    let origin = classify_origin(&tab.current_url);
                    Some((
                        i + 1,
                        tid,
                        tab_display_label(&tab.title, &tab.current_url),
                        format!("{} {}", origin.badge_glyph(), origin.host),
                        active_id == Some(tid),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();

    modal_shell("browser-overview-card", "Tab Overview", 580., theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(theme.size + 3.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("▦ Tab Overview · {} open", tabs.len())),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("overview-new-tab")
                                .role(Role::Button)
                                .aria_label("New tab")
                                .cursor_pointer()
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(4.))
                                .bg(rgb(theme.selection))
                                .text_color(rgb(theme.accent))
                                .on_any_mouse_down(cx.listener(
                                    |this, event: &MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        this.dismiss_overlay(
                                            Some(pointer_button(event.button)),
                                            window,
                                            cx,
                                        );
                                        this.open_new_tab(window, cx);
                                    },
                                ))
                                .child("+"),
                        )
                        .child(
                            div()
                                .id("overview-close")
                                .role(Role::Button)
                                .aria_label("Close overview")
                                .cursor_pointer()
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(4.))
                                .text_color(rgb(theme.secondary))
                                .hover(|s| s.bg(rgb(theme.selection)))
                                .on_any_mouse_down(cx.listener(
                                    |this, event: &MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        this.dismiss_overlay(
                                            Some(pointer_button(event.button)),
                                            window,
                                            cx,
                                        );
                                    },
                                ))
                                .child("Esc"),
                        ),
                ),
        )
        .child(
            div()
                .id("overview-grid")
                .max_h(px(340.))
                .overflow_y_scroll()
                .flex()
                .flex_wrap()
                .gap(px(8.))
                .children(tabs.into_iter().map(|(idx, tid, title, host, is_active)| {
                    div()
                        .id(("overview-tab", idx))
                        .role(Role::Button)
                        .w(px(174.))
                        .p(px(10.))
                        .rounded(px(6.))
                        .bg(rgb(if is_active {
                            theme.selection
                        } else {
                            theme.field
                        }))
                        .border_1()
                        .border_color(rgb(if is_active {
                            theme.accent
                        } else {
                            theme.border
                        }))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .cursor_pointer()
                        .hover(|s| s.border_color(rgb(theme.accent)))
                        .on_any_mouse_down(cx.listener(
                            move |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                if event.button == MouseButton::Middle {
                                    this.close_tab_by_id(tid, window, cx);
                                    return;
                                }
                                if event.button != MouseButton::Left {
                                    return;
                                }
                                this.dismiss_overlay(
                                    Some(pointer_button(event.button)),
                                    window,
                                    cx,
                                );
                                this.activate_tab_by_id(tid, window, cx);
                            },
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(rgb(theme.secondary))
                                        .child(format!("#{idx}")),
                                )
                                .child(
                                    div()
                                        .id(("overview-tab-close", idx))
                                        .role(Role::Button)
                                        .aria_label("Close tab")
                                        .px(px(4.))
                                        .rounded(px(3.))
                                        .text_color(rgb(theme.secondary))
                                        .hover(|s| {
                                            s.bg(rgb(theme.background))
                                                .text_color(rgb(theme.foreground))
                                        })
                                        .on_any_mouse_down(cx.listener(
                                            move |this, _: &MouseDownEvent, window, cx| {
                                                cx.stop_propagation();
                                                this.close_tab_by_id(tid, window, cx);
                                            },
                                        ))
                                        .child("×"),
                                ),
                        )
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .child(title),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(10.))
                                .text_color(rgb(theme.secondary))
                                .child(host),
                        )
                })),
        )
}

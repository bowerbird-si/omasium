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
use omasium_engine::ViewId;
use omasium_store::DownloadState;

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
    DownloadPopover,
    MediaPopover,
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
    // Floating top-bar popovers anchor cleanly beneath the top bar, keeping page visible!
    if matches!(
        kind,
        OverlayKind::WorkspaceDropdown | OverlayKind::DownloadPopover | OverlayKind::MediaPopover
    ) {
        let popover: gpui::AnyElement = match kind {
            OverlayKind::WorkspaceDropdown => {
                render_workspace_dropdown(controller, theme, cx).into_any_element()
            }
            OverlayKind::DownloadPopover => {
                render_download_popover(controller, theme, cx).into_any_element()
            }
            OverlayKind::MediaPopover => {
                render_media_popover(controller, theme, cx).into_any_element()
            }
            _ => unreachable!("matched above"),
        };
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
            .child(popover);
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
        OverlayKind::WorkspaceDropdown
        | OverlayKind::DownloadPopover
        | OverlayKind::MediaPopover => unreachable!("handled above"),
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

fn format_bytes_short(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GiB", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.1} MiB", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.1} KiB", b / 1024.0)
    } else {
        format!("{b:.0} B")
    }
}

fn format_speed_short(bytes_per_sec: i64) -> String {
    if bytes_per_sec <= 0 {
        return String::new();
    }
    format!("{}/s", format_bytes_short(bytes_per_sec))
}

fn render_download_popover(
    controller: &ShellController,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let mut items: Vec<_> = controller.live_downloads().into_iter().cloned().collect();
    items.sort_by(|a, b| {
        b.started_at_ms
            .cmp(&a.started_at_ms)
            .then_with(|| b.download_id.cmp(&a.download_id))
    });
    let has_active = controller.active_download_count() > 0;

    div()
        .id("download-popover")
        .role(Role::Dialog)
        .aria_label("Downloads")
        .absolute()
        .top(px(TOP_BAR_HEIGHT + 4.))
        .right(px(8.))
        .w(px(360.))
        .p(px(10.))
        .rounded(px(7.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.accent))
        .flex()
        .flex_col()
        .gap(px(8.))
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            if event.keystroke.key == "escape" {
                this.dismiss_overlay(None, window, cx);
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
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child(format!("↓ Downloads · {}", items.len())),
                )
                .when(!has_active, |hdr| {
                    hdr.child(
                        div()
                            .id("download-popover-dismiss-pill")
                            .role(Role::Button)
                            .cursor_pointer()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .text_size(px(10.))
                            .text_color(rgb(theme.secondary))
                            .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                            .on_any_mouse_down(cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.dismiss_download_pill(window, cx);
                            }))
                            .child("Hide pill"),
                    )
                }),
        )
        .child(
            div()
                .id("download-popover-list")
                .max_h(px(280.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(6.))
                .map(|list| {
                    if items.is_empty() {
                        list.child(
                            div()
                                .py(px(10.))
                                .text_size(px(11.))
                                .text_color(rgb(theme.secondary))
                                .child("No recent downloads."),
                        )
                    } else {
                        list.children(items.into_iter().enumerate().map(|(idx, dl)| {
                            let dl_id = dl.download_id;
                            let path_for_copy = dl.full_path.clone();
                            let pct = if dl.state == DownloadState::Completed {
                                100
                            } else if dl.total_bytes > 0 {
                                ((dl.received_bytes.max(0).saturating_mul(100)) / dl.total_bytes)
                                    .clamp(0, 100) as i32
                            } else {
                                dl.percent_complete.clamp(0, 100)
                            };
                            let speed = format_speed_short(dl.current_speed);
                            let size_text = if dl.total_bytes > 0 {
                                format!(
                                    "{} / {}",
                                    format_bytes_short(dl.received_bytes),
                                    format_bytes_short(dl.total_bytes)
                                )
                            } else {
                                format_bytes_short(dl.received_bytes)
                            };
                            let state_label = match dl.state {
                                DownloadState::InProgress => {
                                    if speed.is_empty() {
                                        format!("{pct}% · {size_text}")
                                    } else {
                                        format!("{pct}% · {size_text} · {speed}")
                                    }
                                }
                                DownloadState::Paused => format!("Paused · {pct}% · {size_text}"),
                                DownloadState::Completed => format!("Completed · {size_text}"),
                                DownloadState::Cancelled => "Cancelled".to_owned(),
                                DownloadState::Failed => "Failed".to_owned(),
                            };

                            div()
                                .id(("dl-pop-item", idx))
                                .p(px(7.))
                                .rounded(px(5.))
                                .bg(rgb(theme.field))
                                .border_1()
                                .border_color(rgb(theme.border))
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.foreground))
                                                .child(dl.filename.clone()),
                                        )
                                        .when(dl.is_private, |row| {
                                            row.child(
                                                div()
                                                    .flex_none()
                                                    .px(px(4.))
                                                    .py(px(1.))
                                                    .rounded(px(3.))
                                                    .bg(rgb(theme.selection))
                                                    .text_size(px(9.5))
                                                    .text_color(rgb(theme.sun))
                                                    .child("Private"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(rgb(theme.secondary))
                                        .truncate()
                                        .child(state_label),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(4.))
                                        .when(dl.state == DownloadState::InProgress, |bar| {
                                            bar.child(
                                                div()
                                                    .id(("dl-pop-pause", idx))
                                                    .role(Role::Button)
                                                    .cursor_pointer()
                                                    .px(px(6.))
                                                    .py(px(2.))
                                                    .rounded(px(3.))
                                                    .bg(rgb(theme.background))
                                                    .border_1()
                                                    .border_color(rgb(theme.border))
                                                    .text_size(px(10.))
                                                    .text_color(rgb(theme.foreground))
                                                    .hover(|s| s.border_color(rgb(theme.accent)))
                                                    .on_any_mouse_down(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.pause_download_by_id(dl_id, cx);
                                                        },
                                                    ))
                                                    .child("Pause"),
                                            )
                                        })
                                        .when(dl.state == DownloadState::Paused, |bar| {
                                            bar.child(
                                                div()
                                                    .id(("dl-pop-resume", idx))
                                                    .role(Role::Button)
                                                    .cursor_pointer()
                                                    .px(px(6.))
                                                    .py(px(2.))
                                                    .rounded(px(3.))
                                                    .bg(rgb(theme.selection))
                                                    .border_1()
                                                    .border_color(rgb(theme.accent))
                                                    .text_size(px(10.))
                                                    .text_color(rgb(theme.accent))
                                                    .on_any_mouse_down(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.resume_download_by_id(dl_id, cx);
                                                        },
                                                    ))
                                                    .child("Resume"),
                                            )
                                        })
                                        .when(
                                            matches!(
                                                dl.state,
                                                DownloadState::InProgress | DownloadState::Paused
                                            ),
                                            |bar| {
                                                bar.child(
                                                    div()
                                                        .id(("dl-pop-cancel", idx))
                                                        .role(Role::Button)
                                                        .cursor_pointer()
                                                        .px(px(6.))
                                                        .py(px(2.))
                                                        .rounded(px(3.))
                                                        .bg(rgb(theme.background))
                                                        .border_1()
                                                        .border_color(rgb(theme.border))
                                                        .text_size(px(10.))
                                                        .text_color(rgb(theme.secondary))
                                                        .hover(|s| {
                                                            s.border_color(rgb(theme.accent))
                                                                .text_color(rgb(theme.foreground))
                                                        })
                                                        .on_any_mouse_down(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.cancel_download_by_id(
                                                                    dl_id, cx,
                                                                );
                                                            },
                                                        ))
                                                        .child("Cancel"),
                                                )
                                            },
                                        )
                                        .when(!path_for_copy.is_empty(), |bar| {
                                            bar.child(
                                                div()
                                                    .id(("dl-pop-copy", idx))
                                                    .role(Role::Button)
                                                    .cursor_pointer()
                                                    .px(px(6.))
                                                    .py(px(2.))
                                                    .rounded(px(3.))
                                                    .bg(rgb(theme.background))
                                                    .border_1()
                                                    .border_color(rgb(theme.border))
                                                    .text_size(px(10.))
                                                    .text_color(rgb(theme.secondary))
                                                    .hover(|s| {
                                                        s.border_color(rgb(theme.accent))
                                                            .text_color(rgb(theme.foreground))
                                                    })
                                                    .on_any_mouse_down(cx.listener(
                                                        move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.copy_download_path(
                                                                path_for_copy.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child("Copy path"),
                                            )
                                        }),
                                )
                        }))
                    }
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
                .child(
                    div()
                        .id("download-popover-view-archive")
                        .role(Role::Button)
                        .cursor_pointer()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.accent))
                        .hover(|s| s.underline())
                        .on_any_mouse_down(cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_archive(ArchiveScope::Downloads, window, cx);
                        }))
                        .child("View all in Archive (Ctrl+J)"),
                )
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(theme.secondary))
                        .child("Esc"),
                ),
        )
}

fn render_media_popover(
    controller: &ShellController,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let active_tab_id = controller.active_tab_id();
    let rows: Vec<(TabId, ViewId, String, String, bool, bool)> = controller
        .audible_views()
        .into_iter()
        .filter_map(|(vid, audio)| {
            let tab = controller.state().tab_by_view(vid)?;
            let label = if tab.is_private {
                omasium_omarchy::PRIVATE_PLAYBACK_TITLE.to_owned()
            } else {
                tab_display_label(&tab.title, &tab.current_url)
            };
            let host = if tab.is_private {
                "Private tab".to_owned()
            } else {
                classify_origin(&tab.current_url).host
            };
            Some((
                tab.id,
                vid,
                label,
                host,
                audio.muted,
                active_tab_id == Some(tab.id),
            ))
        })
        .collect();

    div()
        .id("media-popover")
        .role(Role::Dialog)
        .aria_label("Audible tabs")
        .absolute()
        .top(px(TOP_BAR_HEIGHT + 4.))
        .right(px(8.))
        .w(px(330.))
        .p(px(10.))
        .rounded(px(7.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.accent))
        .flex()
        .flex_col()
        .gap(px(8.))
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            if event.keystroke.key == "escape" {
                this.dismiss_overlay(None, window, cx);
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
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child(format!("🔊 Audible tabs · {}", rows.len())),
                )
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(theme.secondary))
                        .child("Alt+Shift+M"),
                ),
        )
        .child(
            div()
                .id("media-popover-list")
                .max_h(px(240.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(5.))
                .map(|list| {
                    if rows.is_empty() {
                        list.child(
                            div()
                                .py(px(8.))
                                .text_size(px(11.))
                                .text_color(rgb(theme.secondary))
                                .child("No tabs are currently playing audio."),
                        )
                    } else {
                        list.children(rows.into_iter().enumerate().map(
                            |(idx, (tid, vid, title, host, muted, is_active))| {
                                div()
                                    .id(("media-pop-row", idx))
                                    .role(Role::Button)
                                    .px(px(8.))
                                    .py(px(6.))
                                    .rounded(px(5.))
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
                                    .cursor_pointer()
                                    .hover(|s| s.border_color(rgb(theme.accent)))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .on_any_mouse_down(cx.listener(
                                        move |this, event: &MouseDownEvent, window, cx| {
                                            cx.stop_propagation();
                                            if event.button == MouseButton::Left {
                                                this.dismiss_overlay(
                                                    Some(pointer_button(event.button)),
                                                    window,
                                                    cx,
                                                );
                                                this.activate_tab_by_id(tid, window, cx);
                                            }
                                        },
                                    ))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(11.5))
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
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(("media-pop-mute", idx))
                                            .role(Role::Button)
                                            .aria_label(if muted { "Unmute" } else { "Mute" })
                                            .flex_none()
                                            .px(px(7.))
                                            .py(px(3.))
                                            .rounded(px(4.))
                                            .bg(rgb(theme.background))
                                            .border_1()
                                            .border_color(rgb(theme.border))
                                            .text_size(px(10.))
                                            .text_color(rgb(if muted {
                                                theme.secondary
                                            } else {
                                                theme.accent
                                            }))
                                            .hover(|s| s.border_color(rgb(theme.accent)))
                                            .on_any_mouse_down(cx.listener(
                                                move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.toggle_view_mute(vid, cx);
                                                },
                                            ))
                                            .child(if muted { "🔇 Unmute" } else { "🔊 Mute" }),
                                    )
                            },
                        ))
                    }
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
                .child("Click a tab to jump")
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

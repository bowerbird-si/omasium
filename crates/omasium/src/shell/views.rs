//! Browser-owned modal & floating overlays (`Fable 5.2`):
//! - Command / Search Palette (`Ctrl+K` / `Ctrl+T` / `Ctrl+Shift+P`) -> [`super::palette`]
//! - Keyboard Shortcut Guide (`Ctrl+?`) -> [`super::shortcut_guide`]
//! - Accessible Page Details Dialog (`Ctrl+Shift+D` / Origin identity badge — preserves `a11y-smoke`)
//! - Private-window Reading List write confirmation sheet (Tier 2 decision sheet)
//! - Vivaldi-style Workspace & Profile Switcher Dropdown (`Ctrl+Shift+J` / workspace trigger)
//! - Transient Download & Media popovers
//! - Frozen `Ctrl+Tab` MRU Switcher card -> [`super::switcher`]
//!
//! Full-page native GPUI views (`OverlayKind::Archive`, `OverlayKind::TabOverview`)
//! render directly inside the main content viewport (zero modal box, zero scrim,
//! leaving the 30 px top bar and left rail intact).

use std::cell::Cell;
use std::collections::BTreeSet;

use gpui::accesskit::Action as A11yActionKind;
use gpui::{
    Context, Entity, FocusHandle, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, Role,
    ScrollHandle, div, point, prelude::*, px, rgb,
};
use gpui_base::input::{Input as ChromeInput, InputState};
use omasium::Route;
use omasium::pointer::PointerButton;
use omasium_core::{FolderId, TabId};
use omasium_engine::ViewId;
use omasium_store::DownloadState;

use crate::{Shell, Theme};

pub use super::archive::ArchiveScope;
pub use super::overview::OverviewFilter;
pub use super::settings::SettingsSection;
pub use super::switcher::render_mru_switcher;

use super::cef_engine::ShellController;
use super::context_menu::{ContextMenuState, render_context_menu};
use super::icons::{Icon, WORKSPACE_ICONS, icon_svg, keybind_tooltip, workspace_icon};
use super::layout::{TOP_BAR_HEIGHT, UltraNarrowSide, WorkspaceSwitcherPlacement};
use super::origin::{OriginSecurity, classify_origin, host_from_url, tab_display_label};
use super::palette::{PaletteItem, render_palette_card_with_scroll};
use super::passkey_modal::render_passkey_modal;
use super::shortcut_guide::render_shortcut_guide_modal;
use super::trust_surfaces::render_trust_modal;
use super::vault_picker::render_vault_picker_modal;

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
    PasskeyModal,
    VaultPicker,
    TrustModal,
    Archive,
    TabOverview,
    Settings,
    ShortcutGuide,
    WorkspaceDropdown,
    DownloadPopover,
    MediaPopover,
    ContextMenu,
}

impl OverlayKind {
    /// True if this overlay sits at Tier 2 (Trusted decision sheet / modal dialog)
    /// of the explicit 8-tier Escape stack (`docs/right-panel.md` §5).
    #[must_use]
    pub const fn is_decision_sheet(self) -> bool {
        matches!(
            self,
            Self::Dialog
                | Self::PrivateReadingConsent
                | Self::PasskeyModal
                | Self::VaultPicker
                | Self::TrustModal
        )
    }

    /// True when this view fills the main content viewport natively with zero modal
    /// box and zero scrim, leaving the 30 px top bar and left rail intact.
    #[must_use]
    pub const fn is_full_viewport_page(self) -> bool {
        matches!(self, Self::Archive | Self::TabOverview | Self::Settings)
    }
}

/// Inline folder prompt active inside the vertical left rail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RailFolderPrompt {
    Create {
        parent: Option<FolderId>,
        pinned: bool,
        attach_tab: Option<TabId>,
    },
    Rename {
        folder_id: FolderId,
    },
}

#[derive(Clone, Debug)]
pub struct ShellChromeState {
    pub fullscreen: bool,
    pub fullscreen_bar_revealed: bool,
    pub overlay: Option<OverlayKind>,
    pub archive_scope: ArchiveScope,
    pub palette_selected: usize,
    pub palette_new_tab_mode: bool,
    pub archive_selected: usize,
    pub archive_delete_confirm_id: Option<String>,
    pub overview_filter: OverviewFilter,
    pub overview_selected: usize,
    pub overview_cols: Cell<usize>,
    pub settings_section: SettingsSection,
    pub settings_scroll: ScrollHandle,
    pub workspace_selected: usize,
    pub workspace_dropdown_hovered: Option<usize>,
    pub creating_workspace: bool,
    pub new_workspace_icon: Option<String>,
    pub editing_workspace_icon_idx: Option<usize>,
    pub new_workspace_error: Option<String>,
    pub rail_folder_prompt: Option<RailFolderPrompt>,
    pub rail_folder_error: Option<String>,
    pub workspace_switcher_placement: WorkspaceSwitcherPlacement,
    pub context_menu: Option<ContextMenuState>,
    pub passthrough_ctrl_k_hosts: BTreeSet<String>,
    pub switcher_visible: bool,
    pub peek_open: bool,
    pub ultra_narrow_active_side: UltraNarrowSide,
    pub toast_message: Option<String>,
    palette_scroll: ScrollHandle,
    palette_last_scrolled: Cell<Option<(usize, usize)>>,
    pub archive_scroll: ScrollHandle,
    pub archive_last_scrolled: Cell<Option<(usize, usize)>>,
}

impl Default for ShellChromeState {
    fn default() -> Self {
        Self {
            fullscreen: false,
            fullscreen_bar_revealed: false,
            overlay: None,
            archive_scope: ArchiveScope::Visited,
            palette_selected: 0,
            palette_new_tab_mode: false,
            archive_selected: 0,
            archive_delete_confirm_id: None,
            overview_filter: OverviewFilter::All,
            overview_selected: 0,
            overview_cols: Cell::new(3),
            settings_section: SettingsSection::General,
            settings_scroll: ScrollHandle::new(),
            workspace_selected: 0,
            workspace_dropdown_hovered: None,
            creating_workspace: false,
            new_workspace_icon: None,
            editing_workspace_icon_idx: None,
            new_workspace_error: None,
            rail_folder_prompt: None,
            rail_folder_error: None,
            workspace_switcher_placement: WorkspaceSwitcherPlacement::from_env(),
            context_menu: None,
            passthrough_ctrl_k_hosts: BTreeSet::new(),
            switcher_visible: false,
            peek_open: false,
            ultra_narrow_active_side: UltraNarrowSide::default(),
            toast_message: None,
            palette_scroll: ScrollHandle::new(),
            palette_last_scrolled: Cell::new(None),
            archive_scroll: ScrollHandle::new(),
            archive_last_scrolled: Cell::new(None),
        }
    }
}

impl PartialEq for ShellChromeState {
    fn eq(&self, other: &Self) -> bool {
        self.fullscreen == other.fullscreen
            && self.fullscreen_bar_revealed == other.fullscreen_bar_revealed
            && self.overlay == other.overlay
            && self.archive_scope == other.archive_scope
            && self.palette_selected == other.palette_selected
            && self.palette_new_tab_mode == other.palette_new_tab_mode
            && self.archive_selected == other.archive_selected
            && self.archive_delete_confirm_id == other.archive_delete_confirm_id
            && self.overview_filter == other.overview_filter
            && self.overview_selected == other.overview_selected
            && self.settings_section == other.settings_section
            && self.workspace_selected == other.workspace_selected
            && self.workspace_dropdown_hovered == other.workspace_dropdown_hovered
            && self.creating_workspace == other.creating_workspace
            && self.new_workspace_icon == other.new_workspace_icon
            && self.editing_workspace_icon_idx == other.editing_workspace_icon_idx
            && self.new_workspace_error == other.new_workspace_error
            && self.rail_folder_prompt == other.rail_folder_prompt
            && self.rail_folder_error == other.rail_folder_error
            && self.workspace_switcher_placement == other.workspace_switcher_placement
            && self.context_menu == other.context_menu
            && self.passthrough_ctrl_k_hosts == other.passthrough_ctrl_k_hosts
            && self.switcher_visible == other.switcher_visible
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
        self.archive_delete_confirm_id = None;
        self.overview_selected = 0;
        self.workspace_selected = 0;
        self.workspace_dropdown_hovered = None;
        if kind != OverlayKind::WorkspaceDropdown {
            self.creating_workspace = false;
            self.new_workspace_icon = None;
            self.editing_workspace_icon_idx = None;
            self.new_workspace_error = None;
        }
        if kind != OverlayKind::ContextMenu {
            self.context_menu = None;
        }
        self.palette_last_scrolled.set(None);
        self.palette_scroll.set_offset(point(px(0.), px(0.)));
        self.archive_last_scrolled.set(None);
        self.archive_scroll.set_offset(point(px(0.), px(0.)));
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
        self.archive_delete_confirm_id = None;
        if count == 0 {
            self.archive_selected = 0;
            self.archive_last_scrolled.set(None);
            return;
        }
        let current = self.archive_selected.min(count - 1);
        self.archive_selected = (current + if reverse { count - 1 } else { 1 }) % count;
        self.archive_last_scrolled.set(None);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_overlay(
    shell: &Shell,
    kind: OverlayKind,
    chrome: &ShellChromeState,
    controller: &ShellController,
    rail_open: bool,
    viewport_w: f32,
    viewport_h: f32,
    palette_query: &str,
    palette_items: &[PaletteItem],
    palette_input: &Entity<InputState>,
    new_workspace_input: &Entity<InputState>,
    committed_address: &str,
    document: u64,
    a11y_nodes: usize,
    dialog_close_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    // Floating popovers & context menus anchor directly inside the window, keeping the live page visible!
    if matches!(
        kind,
        OverlayKind::WorkspaceDropdown
            | OverlayKind::DownloadPopover
            | OverlayKind::MediaPopover
            | OverlayKind::ContextMenu
    ) {
        let popover: gpui::AnyElement = match kind {
            OverlayKind::WorkspaceDropdown => render_workspace_dropdown(
                controller,
                rail_open,
                chrome.workspace_switcher_placement,
                chrome.workspace_dropdown_hovered,
                chrome.creating_workspace,
                chrome.new_workspace_icon.as_deref(),
                chrome.editing_workspace_icon_idx,
                chrome.new_workspace_error.as_deref(),
                new_workspace_input,
                theme,
                cx,
            )
            .into_any_element(),
            OverlayKind::DownloadPopover => {
                render_download_popover(controller, theme, cx).into_any_element()
            }
            OverlayKind::MediaPopover => {
                render_media_popover(controller, theme, cx).into_any_element()
            }
            OverlayKind::ContextMenu => {
                if let Some(ref menu) = chrome.context_menu {
                    render_context_menu(menu, viewport_w, viewport_h, theme, cx).into_any_element()
                } else {
                    div().into_any_element()
                }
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
            shell,
            palette_query,
            palette_items,
            chrome.palette_selected,
            chrome.palette_new_tab_mode,
            palette_input,
            &chrome.palette_scroll,
            &chrome.palette_last_scrolled,
            theme,
            cx,
        )
        .into_any_element(),
        OverlayKind::Dialog => render_dialog_card(
            shell,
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
        OverlayKind::PasskeyModal => {
            if let Some(session) = shell.active_passkey_session() {
                render_passkey_modal(session, shell.passkey_modal_focus(), theme, cx)
            } else {
                div().into_any_element()
            }
        }
        OverlayKind::VaultPicker => {
            if let Some(session) = shell.active_vault_session() {
                render_vault_picker_modal(session, shell.vault_modal_focus(), theme, cx)
            } else {
                div().into_any_element()
            }
        }
        OverlayKind::TrustModal => {
            if let Some(modal) = shell.active_trust_modal() {
                render_trust_modal(
                    modal,
                    shell.permission_description(),
                    shell.trust_modal_focus(),
                    theme,
                    cx,
                )
                .into_any_element()
            } else {
                div().into_any_element()
            }
        }
        OverlayKind::ShortcutGuide => {
            let host = host_from_url(committed_address);
            let passthrough = !host.is_empty() && chrome.passthrough_ctrl_k_hosts.contains(&host);
            render_shortcut_guide_modal(committed_address, passthrough, theme, cx)
        }
        OverlayKind::Archive
        | OverlayKind::TabOverview
        | OverlayKind::Settings
        | OverlayKind::WorkspaceDropdown
        | OverlayKind::DownloadPopover
        | OverlayKind::MediaPopover
        | OverlayKind::ContextMenu => unreachable!("rendered outside modal scrim"),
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
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
}

fn render_dialog_card(
    shell: &Shell,
    address: &str,
    document: u64,
    a11y_nodes: usize,
    dialog_close_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let origin = classify_origin(address);
    let (sec_icon, sec_color) = match origin.security {
        OriginSecurity::Insecure => (Icon::Alert, theme.danger),
        OriginSecurity::Secure => (Icon::Lock, theme.accent),
        OriginSecurity::LocalHttp => (Icon::Globe, theme.muted),
        OriginSecurity::Internal | OriginSecurity::Blank => (Icon::InternalPage, theme.muted),
    };
    let dismiss_entity = cx.entity().downgrade();
    let hover_bg = theme.hover_fill();
    modal_shell("browser-dialog", "Page details", 420., theme)
        .child(
            div()
                .id("browser-overlay-heading")
                .role(Role::Heading)
                .aria_label("Page details")
                .text_size(px(theme.text_title()))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme.foreground))
                .child("Page details"),
        )
        .child(
            div()
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child("Page input is paused while this dialog is open."),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(theme.text_ui()))
                .text_color(rgb(theme.foreground))
                .child(icon_svg(sec_icon, 14., sec_color))
                .child(div().min_w_0().truncate().child(format!(
                    "{} · {}",
                    origin.security_label(),
                    address
                ))),
        )
        .child(
            div()
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child(format!(
                    "Document {document} · {a11y_nodes} accessible nodes"
                )),
        )
        .child(shell.media_details(theme, cx))
        .child(shell.site_details(theme, cx))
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
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.foreground))
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .tooltip(keybind_tooltip(
                            "Save to Reading List",
                            Some("Ctrl Alt D"),
                            theme,
                        ))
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
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(theme.accent))
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.accent))
                        .hover(move |s| s.bg(rgb(hover_bg)))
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
    let hover_bg = theme.hover_fill();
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
            .text_size(px(theme.text_title()))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(theme.warning))
            .child("Save from Private window to disk?"),
    )
    .child(
        div()
            .text_size(px(theme.text_ui()))
            .text_color(rgb(theme.muted))
            .child("Saving to the local Reading List writes a plain .md file to disk. Profile and workspace metadata will be omitted."),
    )
    .child(
        div()
            .truncate()
            .font_family(theme.font_mono.clone())
            .text_size(px(theme.text_meta()))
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
                    .rounded(px(5.))
                    .border_1()
                    .border_color(rgb(theme.hairline))
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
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
                    .rounded(px(5.))
                    .border_1()
                    .border_color(rgb(theme.accent))
                    .text_size(px(theme.text_meta()))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme.accent))
                    .hover(move |s| s.bg(rgb(hover_bg)))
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

#[allow(clippy::too_many_arguments)]
fn render_workspace_dropdown(
    controller: &ShellController,
    rail_open: bool,
    placement: WorkspaceSwitcherPlacement,
    hovered_idx: Option<usize>,
    creating_workspace: bool,
    new_workspace_icon: Option<&str>,
    editing_workspace_icon_idx: Option<usize>,
    new_workspace_error: Option<&str>,
    new_workspace_input: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let items = controller.workspace_items();
    let is_private_active = controller.is_private_workspace_active();
    let private_tab_count = controller.private_workspace_tab_count();
    let hover_bg = theme.hover_fill();

    // Footer inspects hovered workspace (falling back to active workspace).
    let focused_item = hovered_idx
        .and_then(|idx| items.get(idx))
        .or_else(|| items.iter().find(|it| it.is_active))
        .or_else(|| items.first());
    let footer_account = focused_item
        .map(|it| format!("Account: {}", it.profile))
        .unwrap_or_else(|| "Account: Main".to_owned());
    let footer_slot = match focused_item.and_then(|it| {
        it.desktop_display
            .as_deref()
            .zip(it.desktop_slot)
            .map(|(d, s)| format!("{d} · slot {s}"))
            .or_else(|| it.desktop_display.clone())
            .or_else(|| it.desktop_slot.map(|s| format!("Display slot {s}")))
    }) {
        Some(slot) => slot,
        None => "Current display".to_owned(),
    };

    let mut card = div()
        .id("workspace-dropdown")
        .role(Role::Dialog)
        .aria_label("Switch workspace")
        .absolute()
        .w(px(264.))
        .rounded(px(8.))
        .overflow_hidden()
        .bg(rgb(theme.field))
        .border_1()
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
        .flex()
        .flex_col()
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            if event.keystroke.key == "escape" {
                if this.chrome.creating_workspace {
                    this.cancel_new_workspace_input(window, cx);
                } else if this.chrome.editing_workspace_icon_idx.is_some() {
                    this.chrome.editing_workspace_icon_idx = None;
                    cx.notify();
                } else {
                    this.dismiss_overlay(None, window, cx);
                }
                cx.stop_propagation();
            }
        }));

    // Anchor cleanly right under the active workspace trigger (`rail_top | topbar | rail_bottom`).
    card = match placement {
        WorkspaceSwitcherPlacement::RailTop if rail_open => {
            card.top(px(TOP_BAR_HEIGHT + 42.)).left(px(8.))
        }
        WorkspaceSwitcherPlacement::RailBottom if rail_open => card.bottom(px(74.)).left(px(8.)),
        WorkspaceSwitcherPlacement::Topbar
        | WorkspaceSwitcherPlacement::RailTop
        | WorkspaceSwitcherPlacement::RailBottom => {
            card.top(px(TOP_BAR_HEIGHT + 4.)).left(px(116.))
        }
    };

    card.child(
        div()
            .px(px(12.))
            .pt(px(10.))
            .pb(px(6.))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(theme.text_meta()))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme.muted))
                    .child("WORKSPACES"),
            )
            .child(
                div()
                    .font_family(theme.font_mono.clone())
                    .text_size(px(10.))
                    .text_color(rgb(theme.muted))
                    .child("Alt 1–9"),
            ),
    )
    .child(
        div()
            .px(px(6.))
            .pb(px(6.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(items.into_iter().map(|item| {
                let idx = item.index;
                let current = item.is_active;
                let shortcut_label = (idx < 9).then(|| format!("Alt {}", idx + 1));
                let ws_icon = workspace_icon(item.icon.as_deref());
                let active_slug = item.icon.clone().unwrap_or_else(|| "layers".to_owned());
                let editing_this_icon = editing_workspace_icon_idx == Some(idx);

                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .id(("ws-row", idx))
                            .role(Role::Button)
                            .aria_label(format!("Switch to workspace {}", item.name))
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .when(current, |r| r.bg(rgb(theme.selection)))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                this.set_workspace_dropdown_hovered(hovered.then_some(idx), cx);
                            }))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.switch_workspace(idx, window, cx);
                                }),
                            )
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        // Clickable workspace icon pill -> opens inline 6x3 icon picker!
                                        div()
                                            .id(("ws-row-icon-btn", idx))
                                            .role(Role::Button)
                                            .aria_label(format!("Change icon for {}", item.name))
                                            .flex_none()
                                            .w(px(24.))
                                            .h(px(24.))
                                            .rounded(px(5.))
                                            .bg(rgb(if editing_this_icon {
                                                theme.wash
                                            } else {
                                                theme.background
                                            }))
                                            .border_1()
                                            .border_color(rgb(if editing_this_icon || current {
                                                theme.accent
                                            } else {
                                                theme.hairline
                                            }))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .hover(|s| s.border_color(rgb(theme.accent)))
                                            .tooltip(keybind_tooltip("Choose icon", None, theme))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.toggle_workspace_icon_picker(idx, cx);
                                                }),
                                            )
                                            .child(icon_svg(
                                                ws_icon,
                                                13.,
                                                if current || editing_this_icon {
                                                    theme.accent
                                                } else {
                                                    theme.muted
                                                },
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(theme.text_ui()))
                                                    .when(current, |t| {
                                                        t.font_weight(FontWeight::SEMIBOLD)
                                                    })
                                                    .text_color(rgb(theme.foreground))
                                                    .child(item.name),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(theme.text_meta()))
                                                    .text_color(rgb(theme.muted))
                                                    .child(item.profile),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .font_family(theme.font_mono.clone())
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(theme.muted))
                                            .child(item.open_tabs.to_string()),
                                    )
                                    .when_some(shortcut_label, |el, sc| {
                                        el.child(
                                            div()
                                                .px(px(4.5))
                                                .py(px(1.))
                                                .rounded(px(4.))
                                                .bg(rgb(theme.background))
                                                .border_1()
                                                .border_color(rgb(theme.hairline))
                                                .font_family(theme.font_mono.clone())
                                                .text_size(px(10.))
                                                .text_color(rgb(theme.muted))
                                                .child(sc),
                                        )
                                    }),
                            ),
                    )
                    .when(editing_this_icon, |col| {
                        col.child(
                            div()
                                .mx(px(4.))
                                .mb(px(4.))
                                .p(px(6.))
                                .rounded(px(6.))
                                .bg(rgb(theme.background))
                                .border_1()
                                .border_color(rgb(theme.hairline))
                                .flex()
                                .flex_col()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(px(10.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(theme.muted))
                                                .child("WORKSPACE ICON"),
                                        )
                                        .child(
                                            div()
                                                .id(("ws-icon-picker-close", idx))
                                                .role(Role::Button)
                                                .cursor_pointer()
                                                .text_size(px(10.))
                                                .text_color(rgb(theme.muted))
                                                .hover(|s| s.text_color(rgb(theme.foreground)))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(|this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.chrome.editing_workspace_icon_idx =
                                                            None;
                                                        cx.notify();
                                                    }),
                                                )
                                                .child("Done"),
                                        ),
                                )
                                .child(div().flex().flex_wrap().gap(px(4.)).children(
                                    WORKSPACE_ICONS.iter().enumerate().map(|(i_idx, choice)| {
                                        let is_selected = active_slug == choice.key;
                                        let slug = choice.key;
                                        div()
                                            .id(("ws-edit-icon", idx * 32 + i_idx))
                                            .role(Role::Button)
                                            .aria_label(format!("Icon: {}", choice.label))
                                            .w(px(34.))
                                            .h(px(28.))
                                            .rounded(px(5.))
                                            .bg(rgb(if is_selected {
                                                theme.wash
                                            } else {
                                                theme.field
                                            }))
                                            .border_1()
                                            .border_color(rgb(if is_selected {
                                                theme.accent
                                            } else {
                                                theme.hairline
                                            }))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .hover(move |s| {
                                                s.bg(rgb(hover_bg)).border_color(rgb(theme.accent))
                                            })
                                            .tooltip(keybind_tooltip(choice.label, None, theme))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.set_workspace_icon(
                                                        idx,
                                                        Some(slug.to_owned()),
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child(icon_svg(
                                                choice.icon,
                                                14.,
                                                if is_selected {
                                                    theme.accent
                                                } else {
                                                    theme.foreground
                                                },
                                            ))
                                    }),
                                )),
                        )
                    })
            })),
    )
    .child(
        // Dedicated ephemeral Privacy Workspace row (`Ctrl+Shift+N`): zero history/session/cookies.
        div()
            .px(px(6.))
            .py(px(5.))
            .border_t_1()
            .border_color(rgb(theme.hairline))
            .child(
                div()
                    .id("ws-private-row")
                    .role(Role::Button)
                    .aria_label("Ephemeral Private workspace")
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .when(is_private_active, |r| r.bg(rgb(theme.selection)))
                    .hover(move |s| s.bg(rgb(hover_bg)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_private_workspace(None, window, cx);
                        }),
                    )
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(14.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(icon_svg(
                                        Icon::PrivateMask,
                                        14.,
                                        if is_private_active || private_tab_count > 0 {
                                            theme.accent
                                        } else {
                                            theme.muted
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(theme.text_ui()))
                                            .when(is_private_active, |t| {
                                                t.font_weight(FontWeight::SEMIBOLD)
                                            })
                                            .text_color(rgb(if is_private_active {
                                                theme.accent
                                            } else {
                                                theme.foreground
                                            }))
                                            .child("Private"),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(theme.muted))
                                            .child("Ephemeral · not saved"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .when(private_tab_count > 0, |el| {
                                el.child(
                                    div()
                                        .font_family(theme.font_mono.clone())
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.muted))
                                        .child(private_tab_count.to_string()),
                                )
                                .child(
                                    div()
                                        .id("ws-private-end-btn")
                                        .role(Role::Button)
                                        .aria_label("End Private session")
                                        .px(px(6.))
                                        .py(px(1.5))
                                        .rounded(px(4.))
                                        .bg(rgb(theme.background))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme.danger))
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.end_private_workspace(window, cx);
                                            }),
                                        )
                                        .child("End"),
                                )
                            })
                            .when(private_tab_count == 0, |el| {
                                el.child(
                                    div()
                                        .px(px(4.5))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(rgb(theme.background))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                        .font_family(theme.font_mono.clone())
                                        .text_size(px(10.))
                                        .text_color(rgb(theme.muted))
                                        .child("Ctrl ⇧ N"),
                                )
                            }),
                    ),
            ),
    )
    .child(
        // Inline `+ New workspace` trigger or live focused name input.
        div()
            .px(px(6.))
            .py(px(6.))
            .border_t_1()
            .border_color(rgb(theme.hairline))
            .map(|section| {
                if creating_workspace {
                    let err_msg = new_workspace_error.map(str::to_owned);
                    let chosen_slug = new_workspace_icon.unwrap_or("layers").to_owned();
                    section.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                // Compact 6x3 icon selector right above the new workspace name input.
                                div()
                                    .p(px(5.))
                                    .rounded(px(6.))
                                    .bg(rgb(theme.background))
                                    .border_1()
                                    .border_color(rgb(theme.hairline))
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(4.))
                                    .children(WORKSPACE_ICONS.iter().enumerate().map(
                                        |(i_idx, choice)| {
                                            let is_selected = chosen_slug == choice.key;
                                            let slug = choice.key;
                                            div()
                                                .id(("ws-new-icon", i_idx))
                                                .role(Role::Button)
                                                .aria_label(format!("Icon: {}", choice.label))
                                                .w(px(34.))
                                                .h(px(26.))
                                                .rounded(px(4.))
                                                .bg(rgb(if is_selected {
                                                    theme.wash
                                                } else {
                                                    theme.field
                                                }))
                                                .border_1()
                                                .border_color(rgb(if is_selected {
                                                    theme.accent
                                                } else {
                                                    theme.hairline
                                                }))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .hover(move |s| {
                                                    s.bg(rgb(hover_bg))
                                                        .border_color(rgb(theme.accent))
                                                })
                                                .tooltip(keybind_tooltip(choice.label, None, theme))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.select_new_workspace_icon(
                                                            slug.to_owned(),
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child(icon_svg(
                                                    choice.icon,
                                                    13.,
                                                    if is_selected {
                                                        theme.accent
                                                    } else {
                                                        theme.foreground
                                                    },
                                                ))
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .h(px(26.))
                                            .px(px(7.))
                                            .rounded(px(5.))
                                            .bg(rgb(theme.background))
                                            .border_1()
                                            .border_color(rgb(if err_msg.is_some() {
                                                theme.warning
                                            } else {
                                                theme.accent
                                            }))
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(ChromeInput::new(new_workspace_input)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("ws-create-confirm")
                                            .role(Role::Button)
                                            .aria_label("Create workspace")
                                            .flex_none()
                                            .h(px(26.))
                                            .px(px(8.))
                                            .rounded(px(5.))
                                            .bg(rgb(theme.selection))
                                            .border_1()
                                            .border_color(rgb(theme.accent))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .text_size(px(theme.text_meta()))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme.accent))
                                            .hover(move |s| s.bg(rgb(hover_bg)))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, window, cx| {
                                                    cx.stop_propagation();
                                                    this.submit_new_workspace(window, cx);
                                                }),
                                            )
                                            .child("Create"),
                                    ),
                            )
                            .when_some(err_msg, |col, msg| {
                                col.child(
                                    div()
                                        .px(px(2.))
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme.warning))
                                        .child(msg),
                                )
                            }),
                    )
                } else {
                    section.child(
                        div()
                            .id("ws-new-workspace-btn")
                            .role(Role::Button)
                            .aria_label("New workspace")
                            .w_full()
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .text_size(px(theme.text_ui()))
                            .text_color(rgb(theme.accent))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.begin_new_workspace_input(window, cx);
                                }),
                            )
                            .child(icon_svg(Icon::Plus, 13., theme.accent))
                            .child(div().font_weight(FontWeight::MEDIUM).child("New workspace")),
                    )
                }
            }),
    )
    .child(
        // Hover-reactive footer displaying hovered workspace's account & Hyprland display slot.
        div()
            .px(px(12.))
            .py(px(8.))
            .bg(rgb(theme.background))
            .border_t_1()
            .border_color(rgb(theme.hairline))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .text_size(px(theme.text_meta()))
            .text_color(rgb(theme.muted))
            .child(div().truncate().child(footer_account))
            .child(
                div()
                    .flex_none()
                    .font_family(theme.font_mono.clone())
                    .text_size(px(10.))
                    .child(footer_slot),
            ),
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
    let hover_bg = theme.hover_fill();

    div()
        .id("download-popover")
        .role(Role::Dialog)
        .aria_label("Downloads")
        .absolute()
        .top(px(TOP_BAR_HEIGHT + 4.))
        .right(px(8.))
        .w(px(360.))
        .p(px(12.))
        .rounded(px(8.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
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
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(theme.text_ui()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child(icon_svg(Icon::Download, 14., theme.accent))
                        .child(format!("Downloads · {}", items.len())),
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
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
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
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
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
                                .p(px(8.))
                                .rounded(px(5.))
                                .bg(rgb(theme.field))
                                .border_1()
                                .border_color(rgb(theme.hairline))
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
                                                .text_size(px(theme.text_ui()))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.foreground))
                                                .child(dl.filename.clone()),
                                        )
                                        .when(dl.is_private, |row| {
                                            row.child(
                                                div()
                                                    .flex_none()
                                                    .px(px(5.))
                                                    .py(px(1.))
                                                    .rounded(px(3.))
                                                    .bg(rgb(theme.wash))
                                                    .text_size(px(10.))
                                                    .text_color(rgb(theme.warning))
                                                    .child("Private"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.muted))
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
                                                    .rounded(px(4.))
                                                    .border_1()
                                                    .border_color(rgb(theme.hairline))
                                                    .text_size(px(theme.text_meta()))
                                                    .text_color(rgb(theme.foreground))
                                                    .hover(move |s| s.bg(rgb(hover_bg)))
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
                                                    .rounded(px(4.))
                                                    .border_1()
                                                    .border_color(rgb(theme.accent))
                                                    .text_size(px(theme.text_meta()))
                                                    .text_color(rgb(theme.accent))
                                                    .hover(move |s| s.bg(rgb(hover_bg)))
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
                                                        .rounded(px(4.))
                                                        .border_1()
                                                        .border_color(rgb(theme.hairline))
                                                        .text_size(px(theme.text_meta()))
                                                        .text_color(rgb(theme.muted))
                                                        .hover(move |s| {
                                                            s.bg(rgb(hover_bg))
                                                                .text_color(rgb(theme.danger))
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
                                                    .rounded(px(4.))
                                                    .border_1()
                                                    .border_color(rgb(theme.hairline))
                                                    .text_size(px(theme.text_meta()))
                                                    .text_color(rgb(theme.muted))
                                                    .hover(move |s| {
                                                        s.bg(rgb(hover_bg))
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
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .id("download-popover-view-archive")
                        .role(Role::Button)
                        .cursor_pointer()
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.accent))
                        .hover(|s| s.underline())
                        .on_any_mouse_down(cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_archive(ArchiveScope::Downloads, window, cx);
                        }))
                        .child("View all in Archive · Ctrl J"),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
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
    let hover_bg = theme.hover_fill();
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
        .p(px(12.))
        .rounded(px(8.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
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
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(theme.text_ui()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child(icon_svg(Icon::VolumeOn, 14., theme.accent))
                        .child(format!("Audible tabs · {}", rows.len())),
                )
                .child(
                    div()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child("Alt ⇧ M"),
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
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child("No tabs are currently playing audio."),
                        )
                    } else {
                        list.children(rows.into_iter().enumerate().map(
                            |(idx, (tid, vid, title, host, muted, is_active))| {
                                let icon_color = if muted { theme.muted } else { theme.accent };
                                div()
                                    .id(("media-pop-row", idx))
                                    .role(Role::Button)
                                    .px(px(8.))
                                    .py(px(6.))
                                    .rounded(px(5.))
                                    .when(is_active, |r| r.bg(rgb(theme.selection)))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(hover_bg)))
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
                                                    .text_size(px(theme.text_ui()))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(theme.foreground))
                                                    .child(title),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(theme.text_meta()))
                                                    .text_color(rgb(theme.muted))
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
                                            .border_1()
                                            .border_color(rgb(theme.hairline))
                                            .flex()
                                            .items_center()
                                            .gap(px(4.))
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(icon_color))
                                            .hover(move |s| s.bg(rgb(hover_bg)))
                                            .on_any_mouse_down(cx.listener(
                                                move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.toggle_view_mute(vid, cx);
                                                },
                                            ))
                                            .child(icon_svg(
                                                if muted {
                                                    Icon::VolumeMuted
                                                } else {
                                                    Icon::VolumeOn
                                                },
                                                12.,
                                                icon_color,
                                            ))
                                            .child(if muted { "Unmute" } else { "Mute" }),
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
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child("Click a tab to jump")
                .child("Esc dismiss"),
        )
}

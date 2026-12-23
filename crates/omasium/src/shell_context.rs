//! Tab Overview, Workspaces, Rail Folders, and Context Menu handlers (`Wave D2`).

use gpui::{ClipboardItem, Context, Window};
use omasium_config::PanelTab;
use omasium_core::{FolderId, FolderKind, PinId, RailEntry, TabId};
use omasium_engine::ViewId;

use crate::shell;
use crate::shell::archive::{ArchiveEntry, ArchiveScope, forget_archive_entry};
use crate::shell::cef_engine::Page;
use crate::shell::context_menu::{ContextMenuAction, ContextMenuState, ContextMenuTarget};
use crate::shell::host_protocol::{ContextMenuEditAction, ContextMenuRequest};
use crate::shell::overview::{
    OverviewFilter, OverviewTarget, collect_overview_sections, step_overview_index,
};
use crate::shell::peek_pip::WindowMode;
use crate::shell::topbar::TopbarNavState;
use crate::shell::views::{OverlayKind, RailFolderPrompt};
use crate::{OpenBrowserWindows, Shell};

impl Shell {
    // -------------------------------------------------------------------------
    // Full-Viewport Tab Overview (`Ctrl+Shift+A`) & Workspaces (`Alt 1–9`)
    // -------------------------------------------------------------------------

    pub(crate) fn set_overview_filter(&mut self, filter: OverviewFilter, cx: &mut Context<Self>) {
        self.chrome.overview_filter = filter;
        self.chrome.overview_selected = 0;
        cx.notify();
    }

    pub(crate) fn step_overview_selection(&mut self, key: &str, cx: &mut Context<Self>) {
        let query = self.overview_filter_input.read(cx).value().to_string();
        let sections =
            collect_overview_sections(self, &self.controller, &query, self.chrome.overview_filter);
        let total = sections.total_len();
        let cols = self.chrome.overview_cols.get();
        self.chrome.overview_selected =
            step_overview_index(self.chrome.overview_selected, total, cols, key);
        cx.notify();
    }

    pub(crate) fn activate_overview_target(
        &mut self,
        target: OverviewTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.overlay = None;
        match target {
            OverviewTarget::Tab(tid) => self.activate_tab_by_id(tid, window, cx),
            OverviewTarget::Pin(pid) => self.activate_pin(pid, window, cx),
        }
    }

    pub(crate) fn activate_selected_overview_card(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.overview_filter_input.read(cx).value().to_string();
        let sections =
            collect_overview_sections(self, &self.controller, &query, self.chrome.overview_filter);
        if let Some(card) = sections.get_flat(self.chrome.overview_selected) {
            let target = card.target;
            self.activate_overview_target(target, window, cx);
        }
    }

    pub(crate) fn close_selected_overview_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.overview_filter_input.read(cx).value().to_string();
        let sections =
            collect_overview_sections(self, &self.controller, &query, self.chrome.overview_filter);
        if let Some(card) = sections.get_flat(self.chrome.overview_selected)
            && let OverviewTarget::Tab(tid) = card.target
        {
            self.close_tab_by_id(tid, window, cx);
        }
    }

    pub(crate) fn switch_workspace(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        if self.find_bar.open {
            self.close_find_in_page(window, cx);
            return;
        }
        if let Some(dt) = &mut self.devtools_drawer
            && dt.inspect_picker_active
        {
            let target_vid = dt.target_view_id;
            dt.inspect_picker_active = false;
            if let Some(host) = &self.host {
                host.send_command(&shell::host_protocol::HostCommand::SetInspectPicker {
                    target_view_id: target_vid.raw(),
                    active: false,
                });
            }
            cx.notify();
            return;
        }
        if self.chrome.overlay == Some(OverlayKind::WorkspaceDropdown) {
            self.chrome.overlay = None;
        }
        self.chrome.workspace_dropdown_hovered = None;
        self.suspend_page_interaction(window, cx);
        let prev_label = self.controller.workspace_chip_label();
        let effects = self.controller.switch_to_workspace_index(index);
        let next_label = self.controller.workspace_chip_label();
        if !effects.is_empty() || next_label != prev_label {
            self.apply_engine_effects(effects, window, cx);
            self.sync_active_native_page(window, cx);
            self.sync_note_editor_for_active_tab(window, cx);
            self.restore_address(window, cx);
            self.controller.save_session_snapshot();
            self.focus_page(window, cx);
            self.show_toast(format!("Switched to {next_label}"), window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn set_workspace_dropdown_hovered(
        &mut self,
        hovered: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if self.chrome.workspace_dropdown_hovered != hovered {
            self.chrome.workspace_dropdown_hovered = hovered;
            cx.notify();
        }
    }

    pub(crate) fn begin_new_workspace_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.creating_workspace = true;
        self.chrome.editing_workspace_icon_idx = None;
        self.chrome.new_workspace_icon = Some("layers".into());
        self.chrome.new_workspace_error = None;
        self.new_workspace_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn select_new_workspace_icon(&mut self, slug: String, cx: &mut Context<Self>) {
        self.chrome.new_workspace_icon = Some(slug);
        cx.notify();
    }

    pub(crate) fn toggle_workspace_icon_picker(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.chrome.editing_workspace_icon_idx == Some(idx) {
            self.chrome.editing_workspace_icon_idx = None;
        } else {
            self.chrome.editing_workspace_icon_idx = Some(idx);
            self.chrome.creating_workspace = false;
        }
        cx.notify();
    }

    pub(crate) fn set_workspace_icon(
        &mut self,
        idx: usize,
        icon: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self
            .controller
            .set_workspace_icon_by_index(idx, icon)
            .is_ok()
        {
            self.chrome.editing_workspace_icon_idx = None;
            self.show_toast_bg("Updated workspace icon", cx);
            cx.notify();
        }
    }

    pub(crate) fn open_workspace_icon_picker_for_active(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.is_private_workspace_active() {
            return;
        }
        let active_idx = self
            .controller
            .workspace_items()
            .iter()
            .find(|w| w.is_active)
            .map_or(0, |w| w.index);
        if self.chrome.overlay != Some(OverlayKind::WorkspaceDropdown) {
            self.open_overlay(OverlayKind::WorkspaceDropdown, window, cx);
        }
        self.chrome.creating_workspace = false;
        self.chrome.editing_workspace_icon_idx = Some(active_idx);
        cx.notify();
    }

    pub(crate) fn cancel_new_workspace_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.creating_workspace = false;
        self.chrome.new_workspace_icon = None;
        self.chrome.new_workspace_error = None;
        self.new_workspace_input
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn open_new_workspace_prompt(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chrome.overlay != Some(OverlayKind::WorkspaceDropdown) {
            self.open_overlay(OverlayKind::WorkspaceDropdown, window, cx);
        }
        self.begin_new_workspace_input(window, cx);
    }

    pub(crate) fn submit_new_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_workspace_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.chrome.new_workspace_error = Some("Enter a workspace name".into());
            cx.notify();
            return;
        }
        let chosen_icon = self.chrome.new_workspace_icon.clone();
        match self
            .controller
            .create_and_activate_workspace_with_icon(&name, chosen_icon)
        {
            Ok((_, created_name, effects)) => {
                self.chrome.creating_workspace = false;
                self.chrome.new_workspace_icon = None;
                self.chrome.new_workspace_error = None;
                self.chrome.overlay = None;
                self.chrome.workspace_dropdown_hovered = None;
                self.new_workspace_input
                    .update(cx, |input, cx| input.set_value(String::new(), window, cx));
                self.suspend_page_interaction(window, cx);
                self.apply_engine_effects(effects, window, cx);
                self.sync_active_native_page(window, cx);
                self.sync_note_editor_for_active_tab(window, cx);
                self.restore_address(window, cx);
                self.focus_page(window, cx);
                self.show_toast(format!("Created workspace \"{created_name}\""), window, cx);
            }
            Err(err) => {
                self.chrome.new_workspace_error = Some(err.to_string());
                cx.notify();
            }
        }
    }

    // -------------------------------------------------------------------------
    // Rail Tab & Pinned Folders (`omasium-core::Folder`)
    // -------------------------------------------------------------------------

    pub(crate) fn begin_rail_folder_prompt(
        &mut self,
        prompt: RailFolderPrompt,
        initial_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.is_private_workspace_active() {
            self.show_toast(
                "Folders are not persisted in Private workspaces",
                window,
                cx,
            );
            return;
        }
        if self.controller.rail_folded() {
            let _ = self.controller.toggle_rail_folded();
        }
        self.chrome.rail_folder_prompt = Some(prompt);
        self.chrome.rail_folder_error = None;
        let initial = initial_text.to_owned();
        self.rail_folder_input.update(cx, |input, cx| {
            input.set_value(initial, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn cancel_rail_folder_prompt(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.rail_folder_prompt = None;
        self.chrome.rail_folder_error = None;
        self.rail_folder_input
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn submit_rail_folder_prompt(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.chrome.rail_folder_prompt.clone() else {
            return;
        };
        let title = self.rail_folder_input.read(cx).value().trim().to_owned();
        if title.is_empty() {
            self.chrome.rail_folder_error = Some("Enter a folder name".into());
            cx.notify();
            return;
        }
        let result = match prompt {
            RailFolderPrompt::Create {
                parent,
                pinned,
                attach_tab: Some(tab_id),
            } => {
                if parent.is_none() {
                    self.controller
                        .create_folder_with_tab(&title, tab_id, pinned)
                        .map(|_| format!("Grouped tab in \"{title}\""))
                } else {
                    self.controller
                        .create_folder_in_active_scope(&title, parent, pinned)
                        .and_then(|fid| self.controller.move_tab_to_folder(tab_id, Some(fid)))
                        .map(|()| format!("Grouped tab in \"{title}\""))
                }
            }
            RailFolderPrompt::Create {
                parent,
                pinned,
                attach_tab: None,
            } => self
                .controller
                .create_folder_in_active_scope(&title, parent, pinned)
                .map(|_| {
                    if pinned {
                        format!("Created pinned folder \"{title}\"")
                    } else {
                        format!("Created folder \"{title}\"")
                    }
                }),
            RailFolderPrompt::Rename { folder_id } => self
                .controller
                .rename_folder(folder_id, &title)
                .map(|()| format!("Renamed folder to \"{title}\"")),
        };
        match result {
            Ok(msg) => {
                self.chrome.rail_folder_prompt = None;
                self.chrome.rail_folder_error = None;
                self.rail_folder_input
                    .update(cx, |input, cx| input.set_value(String::new(), window, cx));
                self.focus_page(window, cx);
                self.show_toast(msg, window, cx);
            }
            Err(err) => {
                self.chrome.rail_folder_error = Some(err.to_string());
                cx.notify();
            }
        }
    }

    pub(crate) fn set_folder_pinned(
        &mut self,
        folder_id: FolderId,
        pinned: bool,
        cx: &mut Context<Self>,
    ) {
        let title = self
            .controller
            .folder(folder_id)
            .map(|f| f.title.clone())
            .unwrap_or_else(|| "Folder".into());
        if self.controller.set_folder_pinned(folder_id, pinned).is_ok() {
            self.show_toast_bg(
                &if pinned {
                    format!("Pinned folder \"{title}\"")
                } else {
                    format!("Unpinned folder \"{title}\"")
                },
                cx,
            );
            cx.notify();
        }
    }

    pub(crate) fn open_folder_context_menu(
        &mut self,
        folder_id: FolderId,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(folder) = self.controller.folder(folder_id) else {
            return;
        };
        let title = folder.title.clone();
        let is_pinned = folder.kind == FolderKind::Pinned;
        let collapsed = folder.collapsed;
        let depth = self.controller.state().folder_depth(folder_id).unwrap_or(1);
        let item_count = folder.pins.len() + folder.tabs.len();
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::FolderRow {
                folder_id,
                title,
                is_pinned,
                collapsed,
                depth,
                item_count,
            },
            window,
            cx,
        );
    }

    // -------------------------------------------------------------------------
    // Native Omarchy-Themed GPUI Context Menu (Web Pages + Browser Chrome)
    // -------------------------------------------------------------------------

    pub(crate) fn open_context_menu_with_target(
        &mut self,
        anchor_x: f32,
        anchor_y: f32,
        target: ContextMenuTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        self.address_editing = false;
        self.cancel_passkey_if_active();
        let menu = ContextMenuState::new(anchor_x, anchor_y, target);
        self.chrome.open_overlay(OverlayKind::ContextMenu);
        self.chrome.context_menu = Some(menu);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn open_web_context_menu(
        &mut self,
        request: ContextMenuRequest,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let nav = self.active_topbar_nav_state();
        let reader_active = self.is_active_tab_in_reader();
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::WebPage {
                inspect_document: self.inspection_document(ViewId::new(request.view_id)),
                request,
                can_go_back: nav.can_go_back,
                can_go_forward: nav.can_go_forward,
                is_loading: nav.is_loading,
                reader_active,
            },
            window,
            cx,
        );
    }

    pub(crate) fn open_tab_context_menu(
        &mut self,
        tab_id: TabId,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.controller.tab(tab_id) else {
            return;
        };
        let view_id = tab.view_id;
        let url = tab.current_url.clone();
        let is_pinned = tab.is_pinned();
        let is_private = tab.is_private;
        let is_muted = view_id.is_some_and(|vid| self.controller.view_audio_state(vid).muted);
        let is_in_split = self
            .controller
            .active_split()
            .is_some_and(|s| s.primary == tab_id || s.secondary == tab_id);
        let has_other_tabs = self.controller.tab_count() > 1;
        let current_win_id = window.window_handle().window_id();
        let has_other_window = cx.try_global::<OpenBrowserWindows>().is_some_and(|reg| {
            reg.entries.iter().any(|(win_handle, shell_weak)| {
                win_handle.window_id() != current_win_id
                    && shell_weak.upgrade().is_some_and(|s| {
                        let read = s.read(cx);
                        read.window_mode == WindowMode::Browser
                            && read.controller.is_private_workspace_active() == is_private
                    })
            })
        });
        let other_unpinned_count = self.controller.other_unpinned_tab_count(tab_id);
        let current_folder_id = tab.folder_id;
        let available_folders = if is_private {
            Vec::new()
        } else {
            self.controller
                .folders_in_active_scope()
                .into_iter()
                .map(|f| (f.id, f.title, f.kind == FolderKind::Pinned))
                .collect()
        };
        let other_workspaces = if is_private {
            Vec::new()
        } else {
            self.controller
                .workspace_items()
                .into_iter()
                .filter(|w| !w.is_active)
                .map(|w| (w.index, w.name, w.icon))
                .collect()
        };
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::TabRow {
                tab_id,
                view_id,
                url,
                is_pinned,
                is_muted,
                is_in_split,
                is_private,
                has_other_tabs,
                has_other_window,
                other_unpinned_count,
                current_folder_id,
                available_folders,
                other_workspaces,
            },
            window,
            cx,
        );
    }

    pub(crate) fn open_pin_context_menu(
        &mut self,
        pin_id: PinId,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pin) = self.controller.pin(pin_id) else {
            return;
        };
        let tab_id = pin.tab_id;
        let url = pin.current_url.clone();
        let view_id = tab_id
            .and_then(|tid| self.controller.tab(tid))
            .and_then(|t| t.view_id);
        let is_private = tab_id
            .and_then(|tid| self.controller.tab(tid))
            .is_some_and(|t| t.is_private);
        let is_muted = view_id.is_some_and(|vid| self.controller.view_audio_state(vid).muted);
        let is_in_split = tab_id.is_some_and(|tid| {
            self.controller
                .active_split()
                .is_some_and(|s| s.primary == tid || s.secondary == tid)
        });
        let has_other_tabs = self.controller.tab_count() > 1;
        let other_unpinned_count = tab_id
            .map(|tid| self.controller.other_unpinned_tab_count(tid))
            .unwrap_or(0);
        let current_folder_id = pin.folder_id;
        let pinned_folders = if is_private {
            Vec::new()
        } else {
            self.controller
                .folders_in_active_scope()
                .into_iter()
                .filter(|f| f.kind == FolderKind::Pinned)
                .map(|f| (f.id, f.title))
                .collect()
        };
        let other_workspaces = if is_private {
            Vec::new()
        } else {
            self.controller
                .workspace_items()
                .into_iter()
                .filter(|w| !w.is_active)
                .map(|w| (w.index, w.name, w.icon))
                .collect()
        };
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::PinnedTab {
                pin_id,
                tab_id,
                view_id,
                url,
                is_muted,
                is_in_split,
                is_private,
                has_other_tabs,
                other_unpinned_count,
                current_folder_id,
                pinned_folders,
                other_workspaces,
            },
            window,
            cx,
        );
    }

    pub(crate) fn open_tab_bar_context_menu(
        &mut self,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let can_reopen_closed = self.controller.has_closed_tabs_to_reopen();
        let is_split = self.controller.active_split().is_some();
        let is_private = self.controller.is_private_workspace_active();
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::TabBar {
                can_reopen_closed,
                is_split,
                is_private,
            },
            window,
            cx,
        );
    }

    pub(crate) fn open_workspace_context_menu(
        &mut self,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_private = self.controller.is_private_workspace_active();
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::WorkspacePill { is_private },
            window,
            cx,
        );
    }

    pub(crate) fn open_origin_context_menu(
        &mut self,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = self.committed_address().to_owned();
        let reader_active = self.is_active_tab_in_reader();
        let has_clipboard_text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .is_some_and(|t| !t.trim().is_empty());
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::OriginPill {
                url,
                reader_active,
                has_clipboard_text,
            },
            window,
            cx,
        );
    }

    pub(crate) fn set_context_menu_hovered(&mut self, idx: Option<usize>, cx: &mut Context<Self>) {
        if let Some(ref mut menu) = self.chrome.context_menu
            && menu.selected != idx
        {
            menu.set_hovered(idx);
            cx.notify();
        }
    }

    pub(crate) fn step_context_menu(&mut self, reverse: bool, cx: &mut Context<Self>) {
        if let Some(ref mut menu) = self.chrome.context_menu {
            menu.step_selection(reverse);
            cx.notify();
        }
    }

    pub(crate) fn activate_context_menu_index(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let action = self
            .chrome
            .context_menu
            .as_mut()
            .and_then(|menu| menu.activate_index(idx));
        if let Some(action) = action {
            self.execute_context_menu_action(action, window, cx);
        } else {
            // Destructive action was armed for 2nd-click confirmation — keep menu open & repaint.
            cx.notify();
        }
    }

    pub(crate) fn activate_selected_context_menu_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.chrome.context_menu.as_ref().and_then(|m| m.selected) else {
            return;
        };
        self.activate_context_menu_index(idx, window, cx);
    }

    pub(crate) fn execute_context_menu_action(
        &mut self,
        action: ContextMenuAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(None, window, cx);
        match action {
            ContextMenuAction::OpenUrlNewTab(url) => {
                self.open_page_in_new_tab(Page::from_stored_url(&url), window, cx);
            }
            ContextMenuAction::OpenUrlBackgroundTab(url) => {
                self.open_page_in_background_tab(Page::from_stored_url(&url), window, cx);
            }
            ContextMenuAction::OpenUrlSplitView(url) => {
                if let Ok((_, effects)) = self.controller.open_url_in_split_view(&url) {
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.sync_note_editor_for_active_tab(window, cx);
                    self.controller.save_session_snapshot();
                    self.focus_page(window, cx);
                    cx.notify();
                }
            }
            ContextMenuAction::OpenUrlPrivate(url) => {
                self.open_private_workspace(Some(Page::from_stored_url(&url)), window, cx);
            }
            ContextMenuAction::CopyText { text, toast } => {
                self.copy_text_with_toast(text, toast, window, cx);
            }
            ContextMenuAction::SearchWeb(query) => {
                if let Some(page) = Page::resolve(&query) {
                    self.open_page_in_new_tab(page, window, cx);
                }
            }
            ContextMenuAction::CefEdit {
                view_id,
                action,
                fallback_copy_text,
            } => {
                if matches!(
                    action,
                    ContextMenuEditAction::Copy | ContextMenuEditAction::Cut
                ) && let Some(text) = fallback_copy_text
                    && !text.is_empty()
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                if let Some(host) = &self.host {
                    host.context_menu_action(ViewId::new(view_id), action);
                }
            }
            ContextMenuAction::Back => self.navigate_back(window, cx),
            ContextMenuAction::Forward => self.navigate_forward(window, cx),
            ContextMenuAction::Reload => self.reload_active_tab(window, cx),
            ContextMenuAction::StopLoad => self.stop_active_tab(window, cx),
            ContextMenuAction::ToggleReaderMode => self.toggle_reader_mode(window, cx),
            ContextMenuAction::SaveToReadingList => {
                self.save_active_to_reading_list(false, window, cx);
            }
            ContextMenuAction::OpenPageDetails => {
                self.open_right_panel_tab(PanelTab::About, window, cx);
            }
            ContextMenuAction::InspectForAgent {
                view_id,
                document,
                x,
                y,
            } => {
                self.inspect_for_agent(ViewId::new(view_id), document, x, y, window, cx);
            }
            ContextMenuAction::InspectElement { view_id, x, y } => {
                self.inspect_element_at(ViewId::new(view_id), x, y, window, cx);
            }
            ContextMenuAction::FindInPage => {
                self.open_find_in_page(window, cx);
            }
            ContextMenuAction::ViewPageSource(url) => {
                self.open_view_source_url(&url, window, cx);
            }
            ContextMenuAction::PrintPagePdf => {
                self.print_active_page_to_pdf(window, cx);
            }
            ContextMenuAction::TogglePinTab(tab_id) => {
                let _ = self.controller.toggle_pin_tab(tab_id);
                self.controller.save_session_snapshot();
                cx.notify();
            }
            ContextMenuAction::UnpinById(pin_id) => {
                let _ = self.controller.unpin_by_id(pin_id);
                self.controller.save_session_snapshot();
                cx.notify();
            }
            ContextMenuAction::OpenTabInSplitView(tab_id) => {
                if let Ok(effects) = self.controller.open_tab_in_split_view(tab_id) {
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.sync_note_editor_for_active_tab(window, cx);
                    self.controller.save_session_snapshot();
                    self.focus_page(window, cx);
                    cx.notify();
                }
            }
            ContextMenuAction::CloseSplitView => {
                self.unsplit_active_view(window, cx);
            }
            ContextMenuAction::DuplicateTab(tab_id) => {
                if let Ok((_, effects)) = self.controller.duplicate_tab(tab_id) {
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.sync_note_editor_for_active_tab(window, cx);
                    self.controller.save_session_snapshot();
                    self.focus_page(window, cx);
                    cx.notify();
                }
            }
            ContextMenuAction::DetachTabToWindow(tab_id) => {
                self.detach_tab_to_new_window(tab_id, window, cx);
            }
            ContextMenuAction::MoveTabToOtherWindow(tab_id) => {
                self.move_tab_to_other_window(tab_id, window, cx);
            }
            ContextMenuAction::OpenInPeek(url) => {
                self.open_peek_window(Some(url), cx);
            }
            ContextMenuAction::MoveTabToWorkspace {
                tab_id,
                workspace_index,
            } => {
                self.move_tab_to_workspace(tab_id, workspace_index, window, cx);
            }
            ContextMenuAction::CreateTabFolder {
                pinned,
                parent,
                attach_tab,
            } => {
                self.begin_rail_folder_prompt(
                    RailFolderPrompt::Create {
                        parent,
                        pinned,
                        attach_tab,
                    },
                    "",
                    window,
                    cx,
                );
            }
            ContextMenuAction::MoveTabToFolder { tab_id, folder_id } => {
                let target_title = folder_id
                    .and_then(|fid| self.controller.folder(fid))
                    .map(|f| f.title.clone());
                if self
                    .controller
                    .move_tab_to_folder(tab_id, folder_id)
                    .is_ok()
                {
                    let msg = match target_title {
                        Some(title) => format!("Moved tab to \"{title}\""),
                        None => "Removed tab from folder".into(),
                    };
                    self.show_toast(msg, window, cx);
                }
            }
            ContextMenuAction::MovePinToFolder { pin_id, folder_id } => {
                let target_title = folder_id
                    .and_then(|fid| self.controller.folder(fid))
                    .map(|f| f.title.clone());
                if self
                    .controller
                    .move_pin_to_folder(pin_id, folder_id)
                    .is_ok()
                {
                    let msg = match target_title {
                        Some(title) => format!("Moved pin to \"{title}\""),
                        None => "Moved pin out of folder".into(),
                    };
                    self.show_toast(msg, window, cx);
                }
            }
            ContextMenuAction::ToggleFolderPinned { folder_id, pinned } => {
                self.set_folder_pinned(folder_id, pinned, cx);
            }
            ContextMenuAction::OpenNewTabInFolder(folder_id) => {
                if let Ok((_, effects)) = self.controller.open_tab_in_folder(folder_id, Page::Start)
                {
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.sync_note_editor_for_active_tab(window, cx);
                    self.restore_address(window, cx);
                    self.focus_page(window, cx);
                    cx.notify();
                }
            }
            ContextMenuAction::RenameFolder(folder_id) => {
                let current = self
                    .controller
                    .folder(folder_id)
                    .map(|f| f.title.clone())
                    .unwrap_or_default();
                self.begin_rail_folder_prompt(
                    RailFolderPrompt::Rename { folder_id },
                    &current,
                    window,
                    cx,
                );
            }
            ContextMenuAction::ToggleFolderCollapsed(folder_id) => {
                self.toggle_folder_collapsed(folder_id, cx);
            }
            ContextMenuAction::ResetFolderPins(folder_id) => {
                if let Ok((count, effects)) = self.controller.reset_folder_pins(folder_id) {
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.show_toast(
                        format!(
                            "Reset {count} {} to home URL",
                            if count == 1 { "pin" } else { "pins" }
                        ),
                        window,
                        cx,
                    );
                }
            }
            ContextMenuAction::UngroupFolder(folder_id) => {
                let title = self
                    .controller
                    .folder(folder_id)
                    .map(|f| f.title.clone())
                    .unwrap_or_else(|| "Folder".into());
                if self.controller.ungroup_folder(folder_id).is_ok() {
                    self.show_toast(format!("Ungrouped \"{title}\""), window, cx);
                }
            }
            ContextMenuAction::DeleteFolder { folder_id, .. } => {
                let title = self
                    .controller
                    .folder(folder_id)
                    .map(|f| f.title.clone())
                    .unwrap_or_else(|| "Folder".into());
                if self.controller.delete_folder(folder_id).is_ok() {
                    self.show_toast(format!("Removed folder \"{title}\""), window, cx);
                }
            }
            ContextMenuAction::ChangeWorkspaceIcon => {
                self.open_workspace_icon_picker_for_active(window, cx);
            }
            ContextMenuAction::ToggleMuteView(view_id) => {
                if view_id.raw() > 0 {
                    self.toggle_view_mute(view_id, cx);
                }
            }
            ContextMenuAction::CloseTab(tab_id) => {
                self.close_tab_by_id(tab_id, window, cx);
            }
            ContextMenuAction::CloseOtherTabs { keep_tab_id, .. } => {
                let mut closed_vids = Vec::new();
                if let Some(win) = self.controller.state().window(self.controller.window_id()) {
                    for &tid in &win.tabs {
                        if tid != keep_tab_id
                            && let Some(tab) = self.controller.tab(tid)
                            && !tab.is_pinned()
                            && let Some(vid) = tab.view_id
                        {
                            closed_vids.push(vid);
                        }
                    }
                }
                if let Ok((closed_ids, effects)) =
                    self.controller.close_other_tabs_with_ids(keep_tab_id)
                {
                    for tid in &closed_ids {
                        self.reader_snapshots.cancel_reader_for_tab(*tid);
                        if let Some(removed) = self.reader_tabs.remove(tid)
                            && let Some(req_id) = removed.pending_request_id
                        {
                            self.reader_snapshot_timeouts.remove(&req_id);
                        }
                        self.mpris.remove_tab(*tid);
                    }
                    for vid in closed_vids {
                        self.pending_reader_nav_timeouts.remove(&vid);
                        self.remove_reader_state_for_view(vid);
                    }
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.sync_note_editor_for_active_tab(window, cx);
                    self.controller.save_session_snapshot();
                    self.focus_page(window, cx);
                    let count = closed_ids.len();
                    if count > 0 {
                        let suffix = if self.controller.is_private_workspace_active() {
                            String::new()
                        } else {
                            " · Ctrl+Shift+T to reopen".into()
                        };
                        self.show_toast(
                            format!(
                                "Closed {count} {}{suffix}",
                                if count == 1 { "tab" } else { "tabs" }
                            ),
                            window,
                            cx,
                        );
                    }
                    cx.notify();
                }
            }
            ContextMenuAction::OpenNewTab => {
                self.open_command_palette(true, window, cx);
            }
            ContextMenuAction::ReopenClosedTab => {
                self.reopen_closed_tab(window, cx);
            }
            ContextMenuAction::NewWorkspace => {
                self.open_new_workspace_prompt(window, cx);
            }
            ContextMenuAction::OpenPrivateWorkspace => {
                self.open_private_workspace(None, window, cx);
            }
            ContextMenuAction::EndPrivateWorkspace => {
                self.end_private_workspace(window, cx);
            }
            ContextMenuAction::OpenArchive => {
                self.open_archive_at_scope(ArchiveScope::Visited, window, cx);
            }
            ContextMenuAction::OpenTabOverview => {
                self.open_overlay(OverlayKind::TabOverview, window, cx);
            }
            ContextMenuAction::ToggleRail => {
                self.toggle_rail(window, cx);
            }
            ContextMenuAction::PasteAndGo => {
                if let Some(raw) = cx.read_from_clipboard().and_then(|item| item.text())
                    && let Some(page) = Page::resolve(raw.trim())
                {
                    self.navigate_to(page, window, cx);
                }
            }
            ContextMenuAction::OpenShieldSettings => {
                self.open_right_panel_tab(PanelTab::About, window, cx);
            }
        }
    }

    pub(crate) fn active_topbar_nav_state(&self) -> TopbarNavState {
        let ctrl_nav = TopbarNavState::from_controller(&self.controller);
        if let Some(view) = self.active_view() {
            TopbarNavState {
                can_go_back: ctrl_nav.can_go_back || view.back_state(),
                can_go_forward: ctrl_nav.can_go_forward || view.forward_state(),
                is_loading: ctrl_nav.is_loading || view.busy_state(),
            }
        } else {
            ctrl_nav
        }
    }

    pub(crate) fn toggle_folder_collapsed(&mut self, folder_id: FolderId, cx: &mut Context<Self>) {
        let _ = self.controller.activate_rail_entry(RailEntry::Folder {
            folder_id,
            collapsed: false,
            contains_active: false,
            item_count: 0,
        });
        self.controller.save_session_snapshot();
        cx.notify();
    }

    pub(crate) fn forget_archive_item(&mut self, entry: ArchiveEntry, cx: &mut Context<Self>) {
        let now_ms = self.now_wall_ms();
        let mut removed = false;
        if let Some(dl_id) = entry.live_download_id {
            removed |= self.controller.remove_live_download(dl_id).is_some();
        }
        if entry.scope == ArchiveScope::Downloads
            && let Some(store_id) = entry.id
        {
            removed |= self.controller.remove_download_record(store_id);
        } else if entry.scope == ArchiveScope::ReadingList
            && let Some(id) = entry.id
            && self.controller.delete_reading_item(id).unwrap_or(false)
        {
            removed = true;
        } else {
            removed |= forget_archive_entry(
                &entry,
                self.controller.store_mut(),
                &self.notes_store,
                now_ms,
            );
        }
        if removed {
            if let Some(id) = entry.id {
                match entry.scope {
                    ArchiveScope::Saved => self
                        .sync_manager
                        .borrow_mut()
                        .record_bookmark_delete(&id.to_string(), now_ms),
                    ArchiveScope::ReadingList => self
                        .sync_manager
                        .borrow_mut()
                        .record_reading_item_delete(&id.to_string(), now_ms),
                    _ => {}
                }
            }
            self.show_toast_bg(format!("Removed \"{}\"", entry.title), cx);
        }
        cx.notify();
    }
}

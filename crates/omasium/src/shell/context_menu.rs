//! Native Omarchy-themed GPUI Context Menu for both CEF web pages and browser chrome.
//!
//! Pure item builders, keyboard-selection wrapping, and viewport edge clamping live
//! here decoupled from GPUI handles so every menu surface and edge case is unit-tested.

use gpui::{Context, FontWeight, MouseButton, Role, div, prelude::*, px, rgb};
use omasium_core::{FolderId, PinId, TabId};
use omasium_engine::ViewId;

use crate::{Shell, Theme};

use super::host_protocol::{ContextMenuEditAction, ContextMenuRequest};
use super::icons::{Icon, icon_svg, workspace_icon};

/// Minimum width (logical px) of the native GPUI context menu.
pub const CONTEXT_MENU_MIN_WIDTH: f32 = 224.0;
/// Maximum width (logical px) before labels truncate cleanly.
pub const CONTEXT_MENU_MAX_WIDTH: f32 = 304.0;
/// Crisp row height (logical px).
pub const CONTEXT_MENU_ROW_HEIGHT: f32 = 28.0;
/// Hairline divider height including vertical breathing room (logical px).
pub const CONTEXT_MENU_DIVIDER_HEIGHT: f32 = 9.0;
/// Vertical padding inside the floating menu card.
pub const CONTEXT_MENU_PADDING_Y: f32 = 5.0;
/// Safe margin from viewport edges so the menu never clips offscreen.
pub const CONTEXT_MENU_EDGE_MARGIN: f32 = 8.0;

/// Concrete action dispatched when a context menu item is clicked or activated with `Enter`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuAction {
    OpenUrlNewTab(String),
    OpenUrlBackgroundTab(String),
    OpenUrlSplitView(String),
    OpenUrlPrivate(String),
    CopyText {
        text: String,
        toast: &'static str,
    },
    SearchWeb(String),
    CefEdit {
        view_id: u64,
        action: ContextMenuEditAction,
        fallback_copy_text: Option<String>,
    },
    Back,
    Forward,
    Reload,
    StopLoad,
    ToggleReaderMode,
    SaveToReadingList,
    OpenPageDetails,
    InspectForAgent {
        view_id: u64,
        document: u64,
        x: i32,
        y: i32,
    },
    InspectElement {
        view_id: u64,
        x: i32,
        y: i32,
    },
    FindInPage,
    ViewPageSource(String),
    PrintPagePdf,
    TogglePinTab(TabId),
    UnpinById(PinId),
    OpenTabInSplitView(TabId),
    CloseSplitView,
    DuplicateTab(TabId),
    DetachTabToWindow(TabId),
    MoveTabToOtherWindow(TabId),
    OpenInPeek(String),
    MoveTabToWorkspace {
        tab_id: TabId,
        workspace_index: usize,
    },
    CreateTabFolder {
        pinned: bool,
        parent: Option<FolderId>,
        attach_tab: Option<TabId>,
    },
    MoveTabToFolder {
        tab_id: TabId,
        folder_id: Option<FolderId>,
    },
    MovePinToFolder {
        pin_id: PinId,
        folder_id: Option<FolderId>,
    },
    ToggleFolderPinned {
        folder_id: FolderId,
        pinned: bool,
    },
    OpenNewTabInFolder(FolderId),
    RenameFolder(FolderId),
    ToggleFolderCollapsed(FolderId),
    ResetFolderPins(FolderId),
    UngroupFolder(FolderId),
    DeleteFolder {
        folder_id: FolderId,
        item_count: usize,
    },
    ChangeWorkspaceIcon,
    ToggleMuteView(ViewId),
    CloseTab(TabId),
    CloseOtherTabs {
        keep_tab_id: TabId,
        count: usize,
    },
    OpenNewTab,
    ReopenClosedTab,
    NewWorkspace,
    OpenPrivateWorkspace,
    EndPrivateWorkspace,
    OpenArchive,
    OpenTabOverview,
    ToggleRail,
    PasteAndGo,
    OpenShieldSettings,
}

impl ContextMenuAction {
    /// Returns an in-menu danger confirmation label when this action requires a second
    /// explicit click / Enter press before executing so destructive bulk actions can never
    /// be triggered by a single stray click.
    #[must_use]
    pub fn confirm_prompt(&self) -> Option<String> {
        match *self {
            Self::CloseOtherTabs { count, .. } if count > 0 => Some(format!(
                "Click again to close {count} {}",
                if count == 1 { "tab" } else { "tabs" }
            )),
            Self::DeleteFolder { item_count, .. } if item_count > 0 => {
                Some(format!("Click again to remove folder ({item_count})"))
            }
            _ => None,
        }
    }
}

/// One actionable row in the Omarchy-themed context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextMenuItem {
    pub id: &'static str,
    pub label: String,
    pub icon: Icon,
    pub shortcut: Option<&'static str>,
    pub enabled: bool,
    pub destructive: bool,
    pub action: ContextMenuAction,
}

/// Entry inside a context menu (either an actionable item or a hairline divider).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuEntry {
    Action(ContextMenuItem),
    Divider,
}

/// Source surface that requested the context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuTarget {
    WebPage {
        request: ContextMenuRequest,
        can_go_back: bool,
        can_go_forward: bool,
        is_loading: bool,
        reader_active: bool,
        inspect_document: Option<u64>,
    },
    TabRow {
        tab_id: TabId,
        view_id: Option<ViewId>,
        url: String,
        is_pinned: bool,
        is_muted: bool,
        is_in_split: bool,
        is_private: bool,
        has_other_tabs: bool,
        has_other_window: bool,
        other_unpinned_count: usize,
        current_folder_id: Option<FolderId>,
        available_folders: Vec<(FolderId, String, bool)>,
        other_workspaces: Vec<(usize, String, Option<String>)>,
    },
    PinnedTab {
        pin_id: PinId,
        tab_id: Option<TabId>,
        view_id: Option<ViewId>,
        url: String,
        is_muted: bool,
        is_in_split: bool,
        is_private: bool,
        has_other_tabs: bool,
        other_unpinned_count: usize,
        current_folder_id: Option<FolderId>,
        pinned_folders: Vec<(FolderId, String)>,
        other_workspaces: Vec<(usize, String, Option<String>)>,
    },
    FolderRow {
        folder_id: FolderId,
        title: String,
        is_pinned: bool,
        collapsed: bool,
        depth: u8,
        item_count: usize,
    },
    TabBar {
        can_reopen_closed: bool,
        is_split: bool,
        is_private: bool,
    },
    WorkspacePill {
        is_private: bool,
    },
    OriginPill {
        url: String,
        reader_active: bool,
        has_clipboard_text: bool,
    },
}

/// Active floating context menu state owned by `ShellChromeState`.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextMenuState {
    pub anchor_x: f32,
    pub anchor_y: f32,
    pub entries: Vec<ContextMenuEntry>,
    pub selected: Option<usize>,
    /// Index of a destructive row currently armed for 2nd-click confirmation.
    pub armed_confirm: Option<usize>,
}

impl ContextMenuState {
    #[must_use]
    pub fn new(anchor_x: f32, anchor_y: f32, target: ContextMenuTarget) -> Self {
        let entries = build_context_menu_entries(target);
        Self {
            anchor_x,
            anchor_y,
            entries,
            selected: None,
            armed_confirm: None,
        }
    }

    /// Move keyboard highlight up (`reverse = true`) or down (`reverse = false`),
    /// wrapping cleanly across enabled action rows and skipping dividers/disabled items.
    pub fn step_selection(&mut self, reverse: bool) {
        let enabled_indices: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| match entry {
                ContextMenuEntry::Action(item) if item.enabled => Some(idx),
                _ => None,
            })
            .collect();
        if enabled_indices.is_empty() {
            self.selected = None;
            self.armed_confirm = None;
            return;
        }
        let next = match self
            .selected
            .and_then(|cur| enabled_indices.iter().position(|&idx| idx == cur))
        {
            Some(pos) => {
                let len = enabled_indices.len();
                let next_pos = if reverse {
                    (pos + len - 1) % len
                } else {
                    (pos + 1) % len
                };
                enabled_indices[next_pos]
            }
            None => {
                if reverse {
                    *enabled_indices.last().expect("non-empty")
                } else {
                    enabled_indices[0]
                }
            }
        };
        if self.armed_confirm != Some(next) {
            self.armed_confirm = None;
        }
        self.selected = Some(next);
    }

    pub fn set_hovered(&mut self, index: Option<usize>) {
        match index {
            Some(idx) => {
                if matches!(
                    self.entries.get(idx),
                    Some(ContextMenuEntry::Action(item)) if item.enabled
                ) {
                    self.selected = Some(idx);
                }
            }
            None => {
                self.selected = None;
            }
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn selected_action(&self) -> Option<ContextMenuAction> {
        let idx = self.selected?;
        match self.entries.get(idx) {
            Some(ContextMenuEntry::Action(item)) if item.enabled => Some(item.action.clone()),
            _ => None,
        }
    }

    /// Activate entry at `idx`. For destructive bulk actions (`confirm_prompt().is_some()`),
    /// the first activation arms the row in place and returns `None` (keeping the menu open);
    /// the second activation returns `Some(action)` to execute.
    pub fn activate_index(&mut self, idx: usize) -> Option<ContextMenuAction> {
        let ContextMenuEntry::Action(item) = self.entries.get(idx)? else {
            return None;
        };
        if !item.enabled {
            return None;
        }
        if item.action.confirm_prompt().is_some() && self.armed_confirm != Some(idx) {
            self.armed_confirm = Some(idx);
            self.selected = Some(idx);
            return None;
        }
        self.armed_confirm = None;
        Some(item.action.clone())
    }
}

/// Normalize whitespace and safely truncate a text selection for `"Search web for \"…\""`.
#[must_use]
pub fn truncate_selection_preview(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = collapsed.chars().count();
    if count <= max_chars {
        collapsed
    } else {
        let clipped: String = collapsed.chars().take(max_chars).collect();
        format!("{clipped}…")
    }
}

fn push_section(entries: &mut Vec<ContextMenuEntry>, items: Vec<ContextMenuItem>) {
    if items.is_empty() {
        return;
    }
    if !entries.is_empty() {
        entries.push(ContextMenuEntry::Divider);
    }
    entries.extend(items.into_iter().map(ContextMenuEntry::Action));
}

/// Build context-aware entries for a web page or browser chrome right-click target.
#[must_use]
pub fn build_context_menu_entries(target: ContextMenuTarget) -> Vec<ContextMenuEntry> {
    let mut entries = Vec::new();
    match target {
        ContextMenuTarget::WebPage {
            request,
            can_go_back,
            can_go_forward,
            is_loading,
            reader_active,
            inspect_document,
        } => {
            let view_id = request.view_id;

            // 1. Link section
            if let Some(link_url) = request
                .link_url
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
            {
                push_section(
                    &mut entries,
                    vec![
                        ContextMenuItem {
                            id: "ctx-link-new-tab",
                            label: "Open link in new tab".into(),
                            icon: Icon::ExternalLink,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::OpenUrlNewTab(link_url.to_owned()),
                        },
                        ContextMenuItem {
                            id: "ctx-link-background-tab",
                            label: "Open link in background tab".into(),
                            icon: Icon::Plus,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::OpenUrlBackgroundTab(link_url.to_owned()),
                        },
                        ContextMenuItem {
                            id: "ctx-link-split-view",
                            label: "Open link in split view".into(),
                            icon: Icon::SplitView,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::OpenUrlSplitView(link_url.to_owned()),
                        },
                        ContextMenuItem {
                            id: "ctx-link-private",
                            label: "Open link in Private".into(),
                            icon: Icon::PrivateMask,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::OpenUrlPrivate(link_url.to_owned()),
                        },
                        ContextMenuItem {
                            id: "ctx-link-copy",
                            label: "Copy link address".into(),
                            icon: Icon::Copy,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::CopyText {
                                text: link_url.to_owned(),
                                toast: "Copied link address",
                            },
                        },
                    ],
                );
            }

            // 2. Selected text section
            let clean_selection = request
                .selection_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(ref sel) = clean_selection {
                let mut sel_items = Vec::new();
                if !request.is_editable {
                    sel_items.push(ContextMenuItem {
                        id: "ctx-sel-copy",
                        label: "Copy".into(),
                        icon: Icon::Copy,
                        shortcut: Some("Ctrl+C"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::CefEdit {
                            view_id,
                            action: ContextMenuEditAction::Copy,
                            fallback_copy_text: Some(sel.clone()),
                        },
                    });
                }
                let preview = truncate_selection_preview(sel, 26);
                sel_items.push(ContextMenuItem {
                    id: "ctx-sel-search",
                    label: format!("Search web for \"{preview}\""),
                    icon: Icon::Search,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::SearchWeb(sel.clone()),
                });
                push_section(&mut entries, sel_items);
            }

            // 3. Editable input section
            if request.is_editable {
                push_section(
                    &mut entries,
                    vec![
                        ContextMenuItem {
                            id: "ctx-edit-undo",
                            label: "Undo".into(),
                            icon: Icon::Undo,
                            shortcut: Some("Ctrl+Z"),
                            enabled: request.can_undo,
                            destructive: false,
                            action: ContextMenuAction::CefEdit {
                                view_id,
                                action: ContextMenuEditAction::Undo,
                                fallback_copy_text: None,
                            },
                        },
                        ContextMenuItem {
                            id: "ctx-edit-redo",
                            label: "Redo".into(),
                            icon: Icon::Redo,
                            shortcut: Some("Ctrl+Y"),
                            enabled: request.can_redo,
                            destructive: false,
                            action: ContextMenuAction::CefEdit {
                                view_id,
                                action: ContextMenuEditAction::Redo,
                                fallback_copy_text: None,
                            },
                        },
                        ContextMenuItem {
                            id: "ctx-edit-cut",
                            label: "Cut".into(),
                            icon: Icon::Cut,
                            shortcut: Some("Ctrl+X"),
                            enabled: request.can_cut,
                            destructive: false,
                            action: ContextMenuAction::CefEdit {
                                view_id,
                                action: ContextMenuEditAction::Cut,
                                fallback_copy_text: clean_selection.clone(),
                            },
                        },
                        ContextMenuItem {
                            id: "ctx-edit-copy",
                            label: "Copy".into(),
                            icon: Icon::Copy,
                            shortcut: Some("Ctrl+C"),
                            enabled: request.can_copy || clean_selection.is_some(),
                            destructive: false,
                            action: ContextMenuAction::CefEdit {
                                view_id,
                                action: ContextMenuEditAction::Copy,
                                fallback_copy_text: clean_selection.clone(),
                            },
                        },
                        ContextMenuItem {
                            id: "ctx-edit-paste",
                            label: "Paste".into(),
                            icon: Icon::Paste,
                            shortcut: Some("Ctrl+V"),
                            enabled: request.can_paste,
                            destructive: false,
                            action: ContextMenuAction::CefEdit {
                                view_id,
                                action: ContextMenuEditAction::Paste,
                                fallback_copy_text: None,
                            },
                        },
                        ContextMenuItem {
                            id: "ctx-edit-select-all",
                            label: "Select all".into(),
                            icon: Icon::SelectAll,
                            shortcut: Some("Ctrl+A"),
                            enabled: request.can_select_all,
                            destructive: false,
                            action: ContextMenuAction::CefEdit {
                                view_id,
                                action: ContextMenuEditAction::SelectAll,
                                fallback_copy_text: None,
                            },
                        },
                    ],
                );
            }

            // 4. Image section
            if request.is_image
                && let Some(src_url) = request
                    .src_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
            {
                push_section(
                    &mut entries,
                    vec![
                        ContextMenuItem {
                            id: "ctx-img-new-tab",
                            label: "Open image in new tab".into(),
                            icon: Icon::Image,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::OpenUrlNewTab(src_url.to_owned()),
                        },
                        ContextMenuItem {
                            id: "ctx-img-copy-url",
                            label: "Copy image address".into(),
                            icon: Icon::Copy,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::CopyText {
                                text: src_url.to_owned(),
                                toast: "Copied image address",
                            },
                        },
                        ContextMenuItem {
                            id: "ctx-img-save",
                            label: "Save image…".into(),
                            icon: Icon::Download,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::CefEdit {
                                view_id,
                                action: ContextMenuEditAction::SaveImage {
                                    url: src_url.to_owned(),
                                },
                                fallback_copy_text: None,
                            },
                        },
                    ],
                );
            }

            // 5. Page section
            let page_url = request.page_url.trim().to_owned();
            let page_items = vec![
                ContextMenuItem {
                    id: "ctx-page-back",
                    label: "Back".into(),
                    icon: Icon::ArrowLeft,
                    shortcut: Some("Alt+Left"),
                    enabled: can_go_back,
                    destructive: false,
                    action: ContextMenuAction::Back,
                },
                ContextMenuItem {
                    id: "ctx-page-forward",
                    label: "Forward".into(),
                    icon: Icon::ArrowRight,
                    shortcut: Some("Alt+Right"),
                    enabled: can_go_forward,
                    destructive: false,
                    action: ContextMenuAction::Forward,
                },
                if is_loading {
                    ContextMenuItem {
                        id: "ctx-page-stop",
                        label: "Stop".into(),
                        icon: Icon::Close,
                        shortcut: Some("Esc"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::StopLoad,
                    }
                } else {
                    ContextMenuItem {
                        id: "ctx-page-reload",
                        label: "Reload".into(),
                        icon: Icon::Reload,
                        shortcut: Some("Ctrl+R"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::Reload,
                    }
                },
            ];
            push_section(&mut entries, page_items);

            let reader_label = if reader_active {
                "Exit Reader Mode"
            } else {
                "Toggle Reader Mode"
            };
            push_section(
                &mut entries,
                vec![
                    ContextMenuItem {
                        id: "ctx-page-reader",
                        label: reader_label.into(),
                        icon: Icon::Reader,
                        shortcut: Some("Ctrl+Alt+R"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::ToggleReaderMode,
                    },
                    ContextMenuItem {
                        id: "ctx-page-save-reading",
                        label: "Save to Reading List".into(),
                        icon: Icon::Bookmark,
                        shortcut: Some("Ctrl+D"),
                        enabled: !page_url.is_empty(),
                        destructive: false,
                        action: ContextMenuAction::SaveToReadingList,
                    },
                    ContextMenuItem {
                        id: "ctx-page-copy-url",
                        label: "Copy page URL".into(),
                        icon: Icon::Copy,
                        shortcut: Some("Ctrl+Shift+C"),
                        enabled: !page_url.is_empty(),
                        destructive: false,
                        action: ContextMenuAction::CopyText {
                            text: page_url.clone(),
                            toast: "Copied page URL",
                        },
                    },
                    ContextMenuItem {
                        id: "ctx-page-find",
                        label: "Find in page…".into(),
                        icon: Icon::Search,
                        shortcut: Some("Ctrl+F"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::FindInPage,
                    },
                    ContextMenuItem {
                        id: "ctx-page-print",
                        label: "Print / Save as PDF…".into(),
                        icon: Icon::Printer,
                        shortcut: Some("Ctrl+P"),
                        enabled: !page_url.is_empty(),
                        destructive: false,
                        action: ContextMenuAction::PrintPagePdf,
                    },
                    ContextMenuItem {
                        id: "ctx-page-details",
                        label: "Page Details".into(),
                        icon: Icon::Info,
                        shortcut: Some("Ctrl+Alt+B"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::OpenPageDetails,
                    },
                    ContextMenuItem {
                        id: "ctx-page-source",
                        label: "View page source".into(),
                        icon: Icon::Code,
                        shortcut: Some("Ctrl+U"),
                        enabled: !page_url.is_empty(),
                        destructive: false,
                        action: ContextMenuAction::ViewPageSource(page_url.clone()),
                    },
                    ContextMenuItem {
                        id: "ctx-page-agent",
                        label: "Inspect to Agent…".into(),
                        icon: Icon::Code,
                        shortcut: None,
                        enabled: inspect_document.is_some(),
                        destructive: false,
                        action: ContextMenuAction::InspectForAgent {
                            view_id,
                            document: inspect_document.unwrap_or_default(),
                            x: request.x,
                            y: request.y,
                        },
                    },
                    ContextMenuItem {
                        id: "ctx-page-inspect",
                        label: "Inspect".into(),
                        icon: Icon::Crosshair,
                        shortcut: Some("F12"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::InspectElement {
                            view_id,
                            x: request.x,
                            y: request.y,
                        },
                    },
                ],
            );
        }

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
        } => {
            let mut primary = Vec::new();
            if !is_private {
                primary.push(ContextMenuItem {
                    id: "ctx-tab-pin",
                    label: if is_pinned { "Unpin tab" } else { "Pin tab" }.into(),
                    icon: Icon::Pin,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::TogglePinTab(tab_id),
                });
            }
            primary.push(if is_in_split {
                ContextMenuItem {
                    id: "ctx-tab-close-split",
                    label: "Close split view".into(),
                    icon: Icon::SplitView,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::CloseSplitView,
                }
            } else {
                ContextMenuItem {
                    id: "ctx-tab-split",
                    label: "Open in Split View".into(),
                    icon: Icon::SplitView,
                    shortcut: None,
                    enabled: has_other_tabs,
                    destructive: false,
                    action: ContextMenuAction::OpenTabInSplitView(tab_id),
                }
            });
            primary.push(ContextMenuItem {
                id: "ctx-tab-duplicate",
                label: "Duplicate tab".into(),
                icon: Icon::ExternalLink,
                shortcut: None,
                enabled: true,
                destructive: false,
                action: ContextMenuAction::DuplicateTab(tab_id),
            });
            primary.push(ContextMenuItem {
                id: "ctx-tab-detach",
                label: "Detach to new window".into(),
                icon: Icon::Maximize,
                shortcut: None,
                enabled: has_other_tabs,
                destructive: false,
                action: ContextMenuAction::DetachTabToWindow(tab_id),
            });
            if has_other_window {
                primary.push(ContextMenuItem {
                    id: "ctx-tab-move-window",
                    label: "Move to other window".into(),
                    icon: Icon::ExternalLink,
                    shortcut: None,
                    enabled: has_other_tabs,
                    destructive: false,
                    action: ContextMenuAction::MoveTabToOtherWindow(tab_id),
                });
            }
            primary.push(ContextMenuItem {
                id: "ctx-tab-peek",
                label: "Open in Little Omasium Peek".into(),
                icon: Icon::ExternalLink,
                shortcut: Some("Ctrl+Alt+O"),
                enabled: !url.trim().is_empty(),
                destructive: false,
                action: ContextMenuAction::OpenInPeek(url.clone()),
            });
            primary.push(ContextMenuItem {
                id: "ctx-tab-mute",
                label: if is_muted { "Unmute tab" } else { "Mute tab" }.into(),
                icon: if is_muted {
                    Icon::VolumeOn
                } else {
                    Icon::VolumeMuted
                },
                shortcut: Some("Alt+Shift+M"),
                enabled: view_id.is_some(),
                destructive: false,
                action: ContextMenuAction::ToggleMuteView(
                    view_id.unwrap_or_else(|| ViewId::new(0)),
                ),
            });
            primary.push(ContextMenuItem {
                id: "ctx-tab-copy-url",
                label: "Copy URL".into(),
                icon: Icon::Copy,
                shortcut: Some("Ctrl+Shift+C"),
                enabled: !url.trim().is_empty(),
                destructive: false,
                action: ContextMenuAction::CopyText {
                    text: url,
                    toast: "Copied tab URL",
                },
            });
            push_section(&mut entries, primary);

            if !is_private {
                // Tab folder grouping section (add to new folder, move to existing folder, or ungroup).
                let mut folder_items = vec![ContextMenuItem {
                    id: "ctx-tab-new-folder",
                    label: "Add to new folder…".into(),
                    icon: Icon::Folder,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::CreateTabFolder {
                        pinned: false,
                        parent: None,
                        attach_tab: Some(tab_id),
                    },
                }];
                for (fid, ftitle, folder_is_pinned) in available_folders {
                    if current_folder_id == Some(fid) {
                        continue;
                    }
                    folder_items.push(ContextMenuItem {
                        id: "ctx-tab-move-folder",
                        label: if folder_is_pinned {
                            format!("Pin to folder: {ftitle}")
                        } else {
                            format!("Move to folder: {ftitle}")
                        },
                        icon: if folder_is_pinned {
                            Icon::Pin
                        } else {
                            Icon::Folder
                        },
                        shortcut: None,
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::MoveTabToFolder {
                            tab_id,
                            folder_id: Some(fid),
                        },
                    });
                }
                if current_folder_id.is_some() {
                    folder_items.push(ContextMenuItem {
                        id: "ctx-tab-remove-folder",
                        label: "Remove from folder".into(),
                        icon: Icon::Folder,
                        shortcut: None,
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::MoveTabToFolder {
                            tab_id,
                            folder_id: None,
                        },
                    });
                }
                push_section(&mut entries, folder_items);

                if !other_workspaces.is_empty() {
                    let move_items = other_workspaces
                        .into_iter()
                        .map(|(workspace_index, ws_name, ws_icon)| ContextMenuItem {
                            id: "ctx-tab-move-workspace",
                            label: format!("Move to {ws_name}"),
                            icon: workspace_icon(ws_icon.as_deref()),
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::MoveTabToWorkspace {
                                tab_id,
                                workspace_index,
                            },
                        })
                        .collect();
                    push_section(&mut entries, move_items);
                } else {
                    push_section(
                        &mut entries,
                        vec![ContextMenuItem {
                            id: "ctx-tab-new-workspace",
                            label: "New workspace…".into(),
                            icon: Icon::Workspace,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::NewWorkspace,
                        }],
                    );
                }
            }

            push_section(
                &mut entries,
                vec![ContextMenuItem {
                    id: "ctx-tab-close",
                    label: "Close tab".into(),
                    icon: Icon::Close,
                    shortcut: Some("Ctrl+W"),
                    enabled: true,
                    destructive: true,
                    action: ContextMenuAction::CloseTab(tab_id),
                }],
            );
            // Separate hairline section + explicit count + 2-click inline confirmation so
            // bulk tab closure can never be hit accidentally when aiming for `Close tab`.
            let close_others_label = if other_unpinned_count == 0 {
                "Close other tabs".into()
            } else {
                format!(
                    "Close {other_unpinned_count} other {}…",
                    if other_unpinned_count == 1 {
                        "tab"
                    } else {
                        "tabs"
                    }
                )
            };
            push_section(
                &mut entries,
                vec![ContextMenuItem {
                    id: "ctx-tab-close-others",
                    label: close_others_label,
                    icon: Icon::Trash,
                    shortcut: None,
                    enabled: other_unpinned_count > 0,
                    destructive: true,
                    action: ContextMenuAction::CloseOtherTabs {
                        keep_tab_id: tab_id,
                        count: other_unpinned_count,
                    },
                }],
            );
        }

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
        } => {
            let mut primary = vec![ContextMenuItem {
                id: "ctx-pin-unpin",
                label: "Unpin tab".into(),
                icon: Icon::Pin,
                shortcut: None,
                enabled: true,
                destructive: false,
                action: ContextMenuAction::UnpinById(pin_id),
            }];
            if let Some(tid) = tab_id {
                primary.push(if is_in_split {
                    ContextMenuItem {
                        id: "ctx-pin-close-split",
                        label: "Close split view".into(),
                        icon: Icon::SplitView,
                        shortcut: None,
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::CloseSplitView,
                    }
                } else {
                    ContextMenuItem {
                        id: "ctx-pin-split",
                        label: "Open in Split View".into(),
                        icon: Icon::SplitView,
                        shortcut: None,
                        enabled: has_other_tabs,
                        destructive: false,
                        action: ContextMenuAction::OpenTabInSplitView(tid),
                    }
                });
                primary.push(ContextMenuItem {
                    id: "ctx-pin-duplicate",
                    label: "Duplicate tab".into(),
                    icon: Icon::ExternalLink,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::DuplicateTab(tid),
                });
            } else {
                primary.push(ContextMenuItem {
                    id: "ctx-pin-open-new",
                    label: "Duplicate tab".into(),
                    icon: Icon::ExternalLink,
                    shortcut: None,
                    enabled: !url.trim().is_empty(),
                    destructive: false,
                    action: ContextMenuAction::OpenUrlNewTab(url.clone()),
                });
            }
            primary.push(ContextMenuItem {
                id: "ctx-pin-mute",
                label: if is_muted { "Unmute tab" } else { "Mute tab" }.into(),
                icon: if is_muted {
                    Icon::VolumeOn
                } else {
                    Icon::VolumeMuted
                },
                shortcut: Some("Alt+Shift+M"),
                enabled: view_id.is_some(),
                destructive: false,
                action: ContextMenuAction::ToggleMuteView(
                    view_id.unwrap_or_else(|| ViewId::new(0)),
                ),
            });
            primary.push(ContextMenuItem {
                id: "ctx-pin-copy-url",
                label: "Copy URL".into(),
                icon: Icon::Copy,
                shortcut: Some("Ctrl+Shift+C"),
                enabled: !url.trim().is_empty(),
                destructive: false,
                action: ContextMenuAction::CopyText {
                    text: url,
                    toast: "Copied tab URL",
                },
            });
            push_section(&mut entries, primary);

            if !is_private {
                let mut pin_folder_items = Vec::new();
                for (fid, ftitle) in pinned_folders {
                    if current_folder_id == Some(fid) {
                        continue;
                    }
                    pin_folder_items.push(ContextMenuItem {
                        id: "ctx-pin-move-folder",
                        label: format!("Move to folder: {ftitle}"),
                        icon: Icon::Folder,
                        shortcut: None,
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::MovePinToFolder {
                            pin_id,
                            folder_id: Some(fid),
                        },
                    });
                }
                if current_folder_id.is_some() {
                    pin_folder_items.push(ContextMenuItem {
                        id: "ctx-pin-remove-folder",
                        label: "Move out of folder".into(),
                        icon: Icon::Folder,
                        shortcut: None,
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::MovePinToFolder {
                            pin_id,
                            folder_id: None,
                        },
                    });
                }
                push_section(&mut entries, pin_folder_items);
            }

            if let Some(tid) = tab_id {
                if !is_private && !other_workspaces.is_empty() {
                    let move_items = other_workspaces
                        .into_iter()
                        .map(|(workspace_index, ws_name, ws_icon)| ContextMenuItem {
                            id: "ctx-pin-move-workspace",
                            label: format!("Move to {ws_name}"),
                            icon: workspace_icon(ws_icon.as_deref()),
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::MoveTabToWorkspace {
                                tab_id: tid,
                                workspace_index,
                            },
                        })
                        .collect();
                    push_section(&mut entries, move_items);
                }
                push_section(
                    &mut entries,
                    vec![ContextMenuItem {
                        id: "ctx-pin-close",
                        label: "Close tab".into(),
                        icon: Icon::Close,
                        shortcut: Some("Ctrl+W"),
                        enabled: true,
                        destructive: true,
                        action: ContextMenuAction::CloseTab(tid),
                    }],
                );
                let close_others_label = if other_unpinned_count == 0 {
                    "Close other tabs".into()
                } else {
                    format!(
                        "Close {other_unpinned_count} other {}…",
                        if other_unpinned_count == 1 {
                            "tab"
                        } else {
                            "tabs"
                        }
                    )
                };
                push_section(
                    &mut entries,
                    vec![ContextMenuItem {
                        id: "ctx-pin-close-others",
                        label: close_others_label,
                        icon: Icon::Trash,
                        shortcut: None,
                        enabled: other_unpinned_count > 0,
                        destructive: true,
                        action: ContextMenuAction::CloseOtherTabs {
                            keep_tab_id: tid,
                            count: other_unpinned_count,
                        },
                    }],
                );
            }
        }

        ContextMenuTarget::FolderRow {
            folder_id,
            title: _,
            is_pinned,
            collapsed,
            depth,
            item_count,
        } => {
            let mut primary = vec![
                ContextMenuItem {
                    id: "ctx-folder-pin-toggle",
                    label: if is_pinned {
                        "Unpin folder".into()
                    } else {
                        "Pin folder".into()
                    },
                    icon: Icon::Pin,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::ToggleFolderPinned {
                        folder_id,
                        pinned: !is_pinned,
                    },
                },
                ContextMenuItem {
                    id: "ctx-folder-new-tab",
                    label: "New tab in folder".into(),
                    icon: Icon::Plus,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::OpenNewTabInFolder(folder_id),
                },
                ContextMenuItem {
                    id: "ctx-folder-rename",
                    label: "Rename folder…".into(),
                    icon: Icon::Note,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::RenameFolder(folder_id),
                },
            ];
            if depth < 2 {
                primary.push(ContextMenuItem {
                    id: "ctx-folder-subfolder",
                    label: "New subfolder…".into(),
                    icon: Icon::Folder,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::CreateTabFolder {
                        pinned: is_pinned,
                        parent: Some(folder_id),
                        attach_tab: None,
                    },
                });
            }
            primary.push(ContextMenuItem {
                id: "ctx-folder-toggle-collapse",
                label: if collapsed {
                    "Expand folder".into()
                } else {
                    "Collapse folder".into()
                },
                icon: if collapsed {
                    Icon::ChevronRight
                } else {
                    Icon::ChevronDown
                },
                shortcut: None,
                enabled: true,
                destructive: false,
                action: ContextMenuAction::ToggleFolderCollapsed(folder_id),
            });
            if is_pinned {
                primary.push(ContextMenuItem {
                    id: "ctx-folder-reset-pins",
                    label: "Reset folder pins to home".into(),
                    icon: Icon::Reload,
                    shortcut: None,
                    enabled: item_count > 0,
                    destructive: false,
                    action: ContextMenuAction::ResetFolderPins(folder_id),
                });
            }
            push_section(&mut entries, primary);

            push_section(
                &mut entries,
                vec![ContextMenuItem {
                    id: "ctx-folder-ungroup",
                    label: "Ungroup tabs".into(),
                    icon: Icon::Folder,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::UngroupFolder(folder_id),
                }],
            );
            push_section(
                &mut entries,
                vec![ContextMenuItem {
                    id: "ctx-folder-delete",
                    label: "Remove folder".into(),
                    icon: Icon::Trash,
                    shortcut: None,
                    enabled: true,
                    destructive: true,
                    action: ContextMenuAction::DeleteFolder {
                        folder_id,
                        item_count,
                    },
                }],
            );
        }

        ContextMenuTarget::TabBar {
            can_reopen_closed,
            is_split,
            is_private,
        } => {
            push_section(
                &mut entries,
                vec![
                    ContextMenuItem {
                        id: "ctx-tabbar-new-tab",
                        label: "New tab".into(),
                        icon: Icon::Plus,
                        shortcut: Some("Ctrl+T"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::OpenNewTab,
                    },
                    ContextMenuItem {
                        id: "ctx-tabbar-reopen-tab",
                        label: "Reopen closed tab".into(),
                        icon: Icon::History,
                        shortcut: Some("Ctrl+Shift+T"),
                        enabled: can_reopen_closed,
                        destructive: false,
                        action: ContextMenuAction::ReopenClosedTab,
                    },
                ],
            );
            if !is_private {
                push_section(
                    &mut entries,
                    vec![
                        ContextMenuItem {
                            id: "ctx-tabbar-new-folder",
                            label: "New tab folder…".into(),
                            icon: Icon::Folder,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::CreateTabFolder {
                                pinned: false,
                                parent: None,
                                attach_tab: None,
                            },
                        },
                        ContextMenuItem {
                            id: "ctx-tabbar-new-pinned-folder",
                            label: "New pinned folder…".into(),
                            icon: Icon::Pin,
                            shortcut: None,
                            enabled: true,
                            destructive: false,
                            action: ContextMenuAction::CreateTabFolder {
                                pinned: true,
                                parent: None,
                                attach_tab: None,
                            },
                        },
                    ],
                );
            }
            let mut ws_items = vec![ContextMenuItem {
                id: "ctx-tabbar-new-workspace",
                label: "New workspace…".into(),
                icon: Icon::Workspace,
                shortcut: None,
                enabled: true,
                destructive: false,
                action: ContextMenuAction::NewWorkspace,
            }];
            if is_private {
                ws_items.push(ContextMenuItem {
                    id: "ctx-tabbar-end-private",
                    label: "End Private session".into(),
                    icon: Icon::PrivateMask,
                    shortcut: None,
                    enabled: true,
                    destructive: true,
                    action: ContextMenuAction::EndPrivateWorkspace,
                });
            } else {
                ws_items.push(ContextMenuItem {
                    id: "ctx-tabbar-private-workspace",
                    label: "New Private workspace".into(),
                    icon: Icon::PrivateMask,
                    shortcut: Some("Ctrl+Shift+N"),
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::OpenPrivateWorkspace,
                });
            }
            push_section(&mut entries, ws_items);

            let mut nav_items = vec![
                ContextMenuItem {
                    id: "ctx-tabbar-overview",
                    label: "Tab Overview".into(),
                    icon: Icon::Overview,
                    shortcut: Some("Ctrl+Shift+A"),
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::OpenTabOverview,
                },
                ContextMenuItem {
                    id: "ctx-tabbar-archive",
                    label: "Open Archive".into(),
                    icon: Icon::History,
                    shortcut: Some("Ctrl+H"),
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::OpenArchive,
                },
            ];
            if is_split {
                nav_items.push(ContextMenuItem {
                    id: "ctx-tabbar-close-split",
                    label: "Close split view".into(),
                    icon: Icon::SplitView,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::CloseSplitView,
                });
            }
            push_section(&mut entries, nav_items);

            push_section(
                &mut entries,
                vec![ContextMenuItem {
                    id: "ctx-tabbar-collapse",
                    label: "Collapse tab bar".into(),
                    icon: Icon::RailLeft,
                    shortcut: Some("Ctrl+B"),
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::ToggleRail,
                }],
            );
        }

        ContextMenuTarget::WorkspacePill { is_private } => {
            let mut ws_items = Vec::new();
            if !is_private {
                ws_items.push(ContextMenuItem {
                    id: "ctx-ws-change-icon",
                    label: "Change workspace icon…".into(),
                    icon: Icon::Spark,
                    shortcut: None,
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::ChangeWorkspaceIcon,
                });
            }
            ws_items.push(ContextMenuItem {
                id: "ctx-ws-new",
                label: "New workspace…".into(),
                icon: Icon::Plus,
                shortcut: None,
                enabled: true,
                destructive: false,
                action: ContextMenuAction::NewWorkspace,
            });
            if is_private {
                ws_items.push(ContextMenuItem {
                    id: "ctx-ws-end-private",
                    label: "End Private session".into(),
                    icon: Icon::PrivateMask,
                    shortcut: None,
                    enabled: true,
                    destructive: true,
                    action: ContextMenuAction::EndPrivateWorkspace,
                });
            } else {
                ws_items.push(ContextMenuItem {
                    id: "ctx-ws-private",
                    label: "New Private workspace".into(),
                    icon: Icon::PrivateMask,
                    shortcut: Some("Ctrl+Shift+N"),
                    enabled: true,
                    destructive: false,
                    action: ContextMenuAction::OpenPrivateWorkspace,
                });
            }
            push_section(&mut entries, ws_items);
            push_section(
                &mut entries,
                vec![
                    ContextMenuItem {
                        id: "ctx-ws-archive",
                        label: "Open Archive".into(),
                        icon: Icon::History,
                        shortcut: Some("Ctrl+H"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::OpenArchive,
                    },
                    ContextMenuItem {
                        id: "ctx-ws-overview",
                        label: "Tab Overview".into(),
                        icon: Icon::Overview,
                        shortcut: Some("Ctrl+Shift+A"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::OpenTabOverview,
                    },
                ],
            );
        }

        ContextMenuTarget::OriginPill {
            url,
            reader_active,
            has_clipboard_text,
        } => {
            push_section(
                &mut entries,
                vec![
                    ContextMenuItem {
                        id: "ctx-origin-copy",
                        label: "Copy URL".into(),
                        icon: Icon::Copy,
                        shortcut: Some("Ctrl+Shift+C"),
                        enabled: !url.trim().is_empty(),
                        destructive: false,
                        action: ContextMenuAction::CopyText {
                            text: url,
                            toast: "Copied URL",
                        },
                    },
                    ContextMenuItem {
                        id: "ctx-origin-paste-go",
                        label: "Paste & Go".into(),
                        icon: Icon::Paste,
                        shortcut: None,
                        enabled: has_clipboard_text,
                        destructive: false,
                        action: ContextMenuAction::PasteAndGo,
                    },
                ],
            );
            push_section(
                &mut entries,
                vec![
                    ContextMenuItem {
                        id: "ctx-origin-reader",
                        label: if reader_active {
                            "Exit Reader Mode"
                        } else {
                            "Toggle Reader Mode"
                        }
                        .into(),
                        icon: Icon::Reader,
                        shortcut: Some("Ctrl+Alt+R"),
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::ToggleReaderMode,
                    },
                    ContextMenuItem {
                        id: "ctx-origin-shield",
                        label: "Shield settings".into(),
                        icon: Icon::ShieldOff,
                        shortcut: None,
                        enabled: true,
                        destructive: false,
                        action: ContextMenuAction::OpenShieldSettings,
                    },
                ],
            );
        }
    }
    entries
}

/// Estimate the rendered logical `(width, height)` of a context menu for edge clamping.
#[must_use]
pub fn estimate_menu_size(entries: &[ContextMenuEntry]) -> (f32, f32) {
    let mut height = CONTEXT_MENU_PADDING_Y * 2.0 + 2.0; // +2 px for top/bottom 1 px border
    let mut width = CONTEXT_MENU_MIN_WIDTH;

    for entry in entries {
        match entry {
            ContextMenuEntry::Divider => {
                height += CONTEXT_MENU_DIVIDER_HEIGHT;
            }
            ContextMenuEntry::Action(item) => {
                height += CONTEXT_MENU_ROW_HEIGHT;
                let label_chars = item.label.chars().count() as f32;
                let shortcut_chars = item
                    .shortcut
                    .map_or(0.0, |s| s.chars().count() as f32 * 6.5 + 16.0);
                let est = 46.0 + label_chars * 7.0 + shortcut_chars;
                width = width.max(est);
            }
        }
    }
    (
        width.clamp(CONTEXT_MENU_MIN_WIDTH, CONTEXT_MENU_MAX_WIDTH),
        height,
    )
}

/// Clamp a cursor-anchored context menu inside `(viewport_w, viewport_h)` so it
/// never clips off the right or bottom edges (flipping cleanly when space permits).
#[must_use]
pub fn clamp_menu_position(
    anchor_x: f32,
    anchor_y: f32,
    menu_w: f32,
    menu_h: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    let margin = CONTEXT_MENU_EDGE_MARGIN;
    let vw = viewport_w.max(1.0);
    let vh = viewport_h.max(1.0);
    let ax = if anchor_x.is_finite() {
        anchor_x
    } else {
        margin
    };
    let ay = if anchor_y.is_finite() {
        anchor_y
    } else {
        margin
    };

    let max_x = (vw - menu_w - margin).max(margin);
    let x = if ax + menu_w <= vw - margin {
        ax.clamp(margin, max_x)
    } else if ax - menu_w >= margin && ax - menu_w <= max_x {
        ax - menu_w
    } else {
        ax.clamp(margin, max_x)
    };

    let max_y = (vh - menu_h - margin).max(margin);
    let y = if ay + menu_h <= vh - margin {
        ay.clamp(margin, max_y)
    } else if ay - menu_h >= margin && ay - menu_h <= max_y {
        ay - menu_h
    } else {
        ay.clamp(margin, max_y)
    };

    (x.round(), y.round())
}

/// Render the floating Omarchy-themed GPUI Context Menu anchored inside the window viewport.
pub fn render_context_menu(
    menu: &ContextMenuState,
    viewport_w: f32,
    viewport_h: f32,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let (menu_w, menu_h) = estimate_menu_size(&menu.entries);
    let (left, top) = clamp_menu_position(
        menu.anchor_x,
        menu.anchor_y,
        menu_w,
        menu_h,
        viewport_w,
        viewport_h,
    );
    let selected = menu.selected;
    let armed_confirm = menu.armed_confirm;
    let wash = theme.wash;
    let danger_wash = Theme::mix_rgb(theme.field, theme.danger, 0.22);
    let fg = theme.foreground;
    let muted = theme.muted;
    let danger = theme.danger;
    let accent = theme.accent;
    let hairline = theme.hairline;
    let font_mono = theme.font_mono.clone();
    let text_ui = theme.text_ui();
    let text_meta = (theme.text_meta() - 0.5).max(10.0);

    div()
        .id("omasium-context-menu")
        .role(Role::Menu)
        .aria_label("Context menu")
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(menu_w))
        .min_w(px(CONTEXT_MENU_MIN_WIDTH))
        .max_w(px(CONTEXT_MENU_MAX_WIDTH))
        .py(px(CONTEXT_MENU_PADDING_Y))
        .px(px(4.))
        .rounded(px(6.))
        .bg(rgb(theme.field))
        .border_1()
        .border_color(rgb(hairline))
        .shadow(theme.card_shadow())
        .flex()
        .flex_col()
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .children(menu.entries.iter().enumerate().map(|(idx, entry)| {
            match entry {
                ContextMenuEntry::Divider => div()
                    .h(px(1.))
                    .my(px(4.))
                    .mx(px(6.))
                    .bg(rgb(hairline))
                    .into_any_element(),
                ContextMenuEntry::Action(item) => {
                    let is_selected = selected == Some(idx);
                    let is_armed = armed_confirm == Some(idx);
                    let enabled = item.enabled;
                    let destructive = item.destructive;
                    let label_color = if !enabled {
                        muted
                    } else if is_armed || (destructive && is_selected) {
                        danger
                    } else {
                        fg
                    };
                    let icon_color = if !enabled {
                        muted
                    } else if is_armed || destructive {
                        danger
                    } else if is_selected {
                        accent
                    } else {
                        muted
                    };
                    let label = if is_armed {
                        item.action
                            .confirm_prompt()
                            .unwrap_or_else(|| item.label.clone())
                    } else {
                        item.label.clone()
                    };
                    let shortcut = if is_armed { None } else { item.shortcut };
                    let icon = if is_armed { Icon::Alert } else { item.icon };
                    let mono = font_mono.clone();

                    div()
                        .id(("ctx-menu-row", idx))
                        .role(Role::MenuItem)
                        .aria_label(label.clone())
                        .h(px(CONTEXT_MENU_ROW_HEIGHT))
                        .px(px(8.))
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .when(!enabled, |row| row.opacity(0.42))
                        .when(enabled, |row| {
                            row.cursor_pointer()
                                .when(is_armed, |r| {
                                    r.bg(rgb(danger_wash)).border_1().border_color(rgb(danger))
                                })
                                .when(!is_armed && is_selected, |r| r.bg(rgb(wash)))
                                .hover(move |s| {
                                    s.bg(rgb(if is_armed { danger_wash } else { wash }))
                                })
                                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                    this.set_context_menu_hovered(hovered.then_some(idx), cx);
                                }))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.activate_context_menu_index(idx, window, cx);
                                    }),
                                )
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(icon_svg(icon, 14., icon_color))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(text_ui))
                                        .when(is_selected || is_armed, |t| {
                                            t.font_weight(FontWeight::MEDIUM)
                                        })
                                        .text_color(rgb(label_color))
                                        .child(label),
                                ),
                        )
                        .when_some(shortcut, |row, sc| {
                            row.child(
                                div()
                                    .flex_none()
                                    .font_family(mono)
                                    .text_size(px(text_meta))
                                    .text_color(rgb(muted))
                                    .child(sc),
                            )
                        })
                        .into_any_element()
                }
            }
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_core::UlidGenerator;

    fn action_ids(entries: &[ContextMenuEntry]) -> Vec<&'static str> {
        entries
            .iter()
            .filter_map(|e| match e {
                ContextMenuEntry::Action(item) => Some(item.id),
                ContextMenuEntry::Divider => None,
            })
            .collect()
    }

    #[test]
    fn web_page_context_menu_builds_link_selection_editable_image_and_plain_sections() {
        // Plain page
        let plain = build_context_menu_entries(ContextMenuTarget::WebPage {
            request: ContextMenuRequest {
                view_id: 1,
                x: 100,
                y: 120,
                page_url: "https://example.com/".into(),
                ..Default::default()
            },
            can_go_back: true,
            can_go_forward: false,
            is_loading: false,
            reader_active: false,
            inspect_document: Some(1),
        });
        let plain_ids = action_ids(&plain);
        assert!(plain_ids.contains(&"ctx-page-back"));
        assert!(plain_ids.contains(&"ctx-page-forward"));
        assert!(plain_ids.contains(&"ctx-page-reload"));
        assert!(plain_ids.contains(&"ctx-page-reader"));
        assert!(plain_ids.contains(&"ctx-page-save-reading"));
        assert!(plain_ids.contains(&"ctx-page-copy-url"));
        assert!(plain_ids.contains(&"ctx-page-details"));
        assert!(!plain_ids.contains(&"ctx-link-new-tab"));
        assert!(!plain_ids.contains(&"ctx-link-background-tab"));
        assert!(!plain_ids.contains(&"ctx-img-save"));

        // Link + selection + editable + image combined
        let rich = build_context_menu_entries(ContextMenuTarget::WebPage {
            request: ContextMenuRequest {
                view_id: 2,
                x: 40,
                y: 50,
                link_url: Some("https://example.com/docs".into()),
                src_url: Some("https://example.com/logo.png".into()),
                page_url: "https://example.com/".into(),
                selection_text: Some(
                    "hello   world from   omasium browser context menu test".into(),
                ),
                is_editable: true,
                can_undo: true,
                can_redo: false,
                can_cut: true,
                can_copy: true,
                can_paste: true,
                can_select_all: true,
                is_image: true,
            },
            can_go_back: false,
            can_go_forward: true,
            is_loading: true,
            reader_active: true,
            inspect_document: None,
        });
        let rich_ids = action_ids(&rich);
        assert_eq!(rich_ids[0], "ctx-link-new-tab");
        assert_eq!(rich_ids[1], "ctx-link-background-tab");
        assert_eq!(rich_ids[2], "ctx-link-split-view");
        assert!(matches!(
            &rich[1],
            ContextMenuEntry::Action(item)
                if item.label == "Open link in background tab"
                    && item.action
                        == ContextMenuAction::OpenUrlBackgroundTab(
                            "https://example.com/docs".into()
                        )
        ));
        assert!(rich_ids.contains(&"ctx-link-copy"));
        assert!(rich_ids.contains(&"ctx-sel-search"));
        // Editable provides Copy so no duplicate selection Copy row is added.
        assert!(!rich_ids.contains(&"ctx-sel-copy"));
        assert!(rich_ids.contains(&"ctx-edit-undo"));
        assert!(rich_ids.contains(&"ctx-edit-redo"));
        assert!(rich_ids.contains(&"ctx-edit-cut"));
        assert!(rich_ids.contains(&"ctx-edit-copy"));
        assert!(rich_ids.contains(&"ctx-edit-paste"));
        assert!(rich_ids.contains(&"ctx-edit-select-all"));
        assert!(rich_ids.contains(&"ctx-img-new-tab"));
        assert!(rich_ids.contains(&"ctx-img-copy-url"));
        assert!(rich_ids.contains(&"ctx-img-save"));
        assert!(rich_ids.contains(&"ctx-page-stop"));

        // Selection preview truncates safely without panicking on UTF-8 boundaries.
        let truncated = truncate_selection_preview("日本語のテスト文字列を安全に省略する確認", 8);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated.chars().count(), 9);
    }

    #[test]
    fn chrome_context_menus_build_tab_workspace_and_origin_entries() {
        let mut ulids = UlidGenerator::default();
        let tab_id = TabId::from_ulid(ulids.generate(1_700_000_000_000));

        let tab_entries = build_context_menu_entries(ContextMenuTarget::TabRow {
            tab_id,
            view_id: Some(ViewId::new(7)),
            url: "https://omarchy.org".into(),
            is_pinned: false,
            is_muted: false,
            is_in_split: false,
            is_private: false,
            has_other_tabs: true,
            has_other_window: false,
            other_unpinned_count: 3,
            current_folder_id: None,
            available_folders: vec![],
            other_workspaces: vec![(1, "Research".into(), Some("globe".into()))],
        });
        let tab_ids = action_ids(&tab_entries);
        assert_eq!(
            tab_ids,
            vec![
                "ctx-tab-pin",
                "ctx-tab-split",
                "ctx-tab-duplicate",
                "ctx-tab-detach",
                "ctx-tab-peek",
                "ctx-tab-mute",
                "ctx-tab-copy-url",
                "ctx-tab-new-folder",
                "ctx-tab-move-workspace",
                "ctx-tab-close",
                "ctx-tab-close-others",
            ]
        );
        // Verify hairline divider separates `Close tab` from `Close 3 other tabs…`.
        let close_pos = tab_entries
            .iter()
            .position(|e| matches!(e, ContextMenuEntry::Action(i) if i.id == "ctx-tab-close"))
            .unwrap();
        assert!(matches!(
            tab_entries.get(close_pos + 1),
            Some(ContextMenuEntry::Divider)
        ));

        // Verify two-step inline confirmation for `Close other tabs`.
        let mut menu = ContextMenuState::new(
            40.0,
            40.0,
            ContextMenuTarget::TabRow {
                tab_id,
                view_id: Some(ViewId::new(7)),
                url: "https://omarchy.org".into(),
                is_pinned: false,
                is_muted: false,
                is_in_split: false,
                is_private: false,
                has_other_tabs: true,
                has_other_window: false,
                other_unpinned_count: 3,
                current_folder_id: None,
                available_folders: vec![],
                other_workspaces: vec![],
            },
        );
        let close_others_idx = menu
            .entries
            .iter()
            .position(
                |e| matches!(e, ContextMenuEntry::Action(i) if i.id == "ctx-tab-close-others"),
            )
            .unwrap();
        // First click arms confirmation instead of executing!
        assert_eq!(menu.activate_index(close_others_idx), None);
        assert_eq!(menu.armed_confirm, Some(close_others_idx));
        // Second click executes!
        assert_eq!(
            menu.activate_index(close_others_idx),
            Some(ContextMenuAction::CloseOtherTabs {
                keep_tab_id: tab_id,
                count: 3,
            })
        );

        let tabbar_entries = build_context_menu_entries(ContextMenuTarget::TabBar {
            can_reopen_closed: true,
            is_split: true,
            is_private: false,
        });
        let tabbar_ids = action_ids(&tabbar_entries);
        assert!(tabbar_ids.contains(&"ctx-tabbar-new-tab"));
        assert!(tabbar_ids.contains(&"ctx-tabbar-reopen-tab"));
        assert!(tabbar_ids.contains(&"ctx-tabbar-new-folder"));
        assert!(tabbar_ids.contains(&"ctx-tabbar-new-pinned-folder"));
        assert!(tabbar_ids.contains(&"ctx-tabbar-private-workspace"));
        assert!(tabbar_ids.contains(&"ctx-tabbar-close-split"));
        assert!(tabbar_ids.contains(&"ctx-tabbar-collapse"));

        let folder_id = omasium_core::FolderId::from_ulid(ulids.generate(1_700_000_000_010));
        let mut folder_menu = ContextMenuState::new(
            30.0,
            30.0,
            ContextMenuTarget::FolderRow {
                folder_id,
                title: "Research".into(),
                is_pinned: false,
                collapsed: false,
                depth: 1,
                item_count: 2,
            },
        );
        let folder_ids = action_ids(&folder_menu.entries);
        assert!(folder_ids.contains(&"ctx-folder-pin-toggle"));
        assert!(folder_ids.contains(&"ctx-folder-new-tab"));
        assert!(folder_ids.contains(&"ctx-folder-rename"));
        assert!(folder_ids.contains(&"ctx-folder-subfolder"));
        assert!(folder_ids.contains(&"ctx-folder-ungroup"));
        assert!(folder_ids.contains(&"ctx-folder-delete"));
        let del_idx = folder_menu
            .entries
            .iter()
            .position(|e| matches!(e, ContextMenuEntry::Action(i) if i.id == "ctx-folder-delete"))
            .unwrap();
        assert_eq!(folder_menu.activate_index(del_idx), None);
        assert_eq!(
            folder_menu.activate_index(del_idx),
            Some(ContextMenuAction::DeleteFolder {
                folder_id,
                item_count: 2
            })
        );

        let ws_entries =
            build_context_menu_entries(ContextMenuTarget::WorkspacePill { is_private: false });
        assert_eq!(
            action_ids(&ws_entries),
            vec![
                "ctx-ws-change-icon",
                "ctx-ws-new",
                "ctx-ws-private",
                "ctx-ws-archive",
                "ctx-ws-overview"
            ]
        );

        let origin_entries = build_context_menu_entries(ContextMenuTarget::OriginPill {
            url: "https://example.com".into(),
            reader_active: false,
            has_clipboard_text: true,
        });
        assert_eq!(
            action_ids(&origin_entries),
            vec![
                "ctx-origin-copy",
                "ctx-origin-paste-go",
                "ctx-origin-reader",
                "ctx-origin-shield",
            ]
        );
    }

    #[test]
    fn edge_clamping_flips_and_clamps_within_viewport_bounds() {
        let (x, y) = clamp_menu_position(100.0, 120.0, 240.0, 200.0, 1200.0, 800.0);
        assert_eq!((x, y), (100.0, 120.0));

        // Near bottom-right corner -> flips left & up so it stays completely inside viewport.
        let (rx, ry) = clamp_menu_position(1180.0, 780.0, 240.0, 200.0, 1200.0, 800.0);
        assert!(rx >= CONTEXT_MENU_EDGE_MARGIN);
        assert!(ry >= CONTEXT_MENU_EDGE_MARGIN);
        assert!(rx + 240.0 <= 1200.0 - CONTEXT_MENU_EDGE_MARGIN);
        assert!(ry + 200.0 <= 800.0 - CONTEXT_MENU_EDGE_MARGIN);

        // Tiny viewport clamps safely to margin without negative coords.
        let (sx, sy) = clamp_menu_position(500.0, 500.0, 240.0, 300.0, 220.0, 200.0);
        assert_eq!(
            (sx, sy),
            (CONTEXT_MENU_EDGE_MARGIN, CONTEXT_MENU_EDGE_MARGIN)
        );
    }

    #[test]
    fn keyboard_selection_wraps_across_enabled_items_and_skips_dividers_and_disabled() {
        let mut menu = ContextMenuState::new(
            50.0,
            50.0,
            ContextMenuTarget::OriginPill {
                url: "https://example.com".into(),
                reader_active: false,
                has_clipboard_text: false, // Paste & Go disabled
            },
        );
        // Entries: [0: Copy (enabled), 1: Paste & Go (disabled), 2: Divider, 3: Reader (enabled), 4: Shield (enabled)]
        assert_eq!(menu.selected, None);

        menu.step_selection(false);
        assert_eq!(menu.selected, Some(0));

        // Down skips disabled row 1 and divider 2 -> lands on 3!
        menu.step_selection(false);
        assert_eq!(menu.selected, Some(3));

        menu.step_selection(false);
        assert_eq!(menu.selected, Some(4));

        // Wraps back to 0!
        menu.step_selection(false);
        assert_eq!(menu.selected, Some(0));

        // Up from 0 wraps cleanly to last enabled item 4!
        menu.step_selection(true);
        assert_eq!(menu.selected, Some(4));
        assert_eq!(
            menu.selected_action(),
            Some(ContextMenuAction::OpenShieldSettings)
        );
    }
}

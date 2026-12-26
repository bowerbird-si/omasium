//! Headless GPUI Chrome Inspection (`shell.ui_tree` + `--dump-chrome-tree`).
//!
//! Captures a deterministic, structured JSON snapshot of the live GPUI browser
//! chrome (window geometry, top bar, left rail, tabs, right panel, embedded
//! agent terminal, active overlays/modals, and focus region) strictly for paired
//! owner callers and headless CLI diagnostics.

use gpui::{Context, Focusable, Window};
use omasium::geometry::PageBounds;
use omasium_config::PanelTab;
use serde::{Deserialize, Serialize};

use crate::Shell;
use crate::shell::agent_tab::AgentStatus;
use crate::shell::layout::{ChromeRect, PanelPresentation, ULTRA_NARROW_WINDOW_WIDTH};
use crate::shell::panel::RightPanelSurface;
use crate::shell::shortcuts::FocusRegion;
use crate::shell::views::OverlayKind;

/// Current version of the `shell.ui_tree` JSON schema.
pub const CHROME_TREE_SCHEMA_VERSION: u32 = 1;

/// Logical bounding rectangle in window DIP coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChromeRectSnapshot {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl From<ChromeRect> for ChromeRectSnapshot {
    fn from(r: ChromeRect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}

impl From<PageBounds> for ChromeRectSnapshot {
    fn from(b: PageBounds) -> Self {
        Self {
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
        }
    }
}

/// Top-level window metadata included in [`ChromeTreeSnapshot`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChromeWindowInfo {
    pub window_id: String,
    pub window_mode: String,
    pub app_id: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub is_private_workspace: bool,
    pub width: f32,
    pub height: f32,
    pub scale_factor: f32,
    pub focus_region: String,
    pub active_tab_id: Option<String>,
    pub tab_count: usize,
    pub split_active: bool,
}

/// Resolved spatial layout of top bar, left rail, right panel, and page viewport.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChromeLayoutSummary {
    pub top_bar: ChromeRectSnapshot,
    pub left_rail: Option<ChromeRectSnapshot>,
    pub left_rail_presentation: String,
    pub page_bounds: ChromeRectSnapshot,
    pub right_panel: Option<ChromeRectSnapshot>,
    pub right_panel_presentation: String,
    pub right_panel_tab: Option<String>,
    pub ultra_narrow: bool,
}

/// Active overlays, modals, and transient chrome surfaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromeOverlaySnapshot {
    pub active_overlay: Option<String>,
    pub find_bar_open: bool,
    pub devtools_open: bool,
    pub passkey_modal: bool,
    pub vault_picker: bool,
    pub permission_prompts: usize,
    pub before_unload_prompt: bool,
    pub private_step_active: bool,
    pub context_menu_open: bool,
    pub toast: Option<String>,
}

/// Per-tab summary exposed to owner callers inside `shell.ui_tree`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromeTabSummary {
    pub tab_id: String,
    pub title: String,
    pub url: String,
    pub origin: String,
    pub active: bool,
    pub pinned: bool,
    pub loading: bool,
    pub reader_mode: bool,
    pub is_private: bool,
    pub muted: bool,
    pub audible: bool,
    pub split_pane: Option<String>,
    pub agent_controlled: bool,
    pub agent_label: Option<String>,
}

/// Hierarchical accessibility-inspired chrome node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChromeNode {
    pub id: String,
    pub role: String,
    pub label: Option<String>,
    pub bounds: Option<ChromeRectSnapshot>,
    pub focused: bool,
    pub selected: bool,
    pub checked: Option<bool>,
    pub expanded: Option<bool>,
    pub disabled: bool,
    pub value: Option<String>,
    pub children: Vec<ChromeNode>,
}

impl ChromeNode {
    fn new(id: impl Into<String>, role: impl Into<String>, label: Option<String>) -> Self {
        Self {
            id: id.into(),
            role: role.into(),
            label,
            bounds: None,
            focused: false,
            selected: false,
            checked: None,
            expanded: None,
            disabled: false,
            value: None,
            children: Vec::new(),
        }
    }

    fn with_bounds(mut self, bounds: ChromeRectSnapshot) -> Self {
        self.bounds = Some(bounds);
        self
    }

    fn with_focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    fn with_selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn with_checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }

    fn with_expanded(mut self, expanded: bool) -> Self {
        self.expanded = Some(expanded);
        self
    }

    fn with_value(mut self, value: Option<String>) -> Self {
        self.value = value;
        self
    }

    fn with_children(mut self, children: Vec<ChromeNode>) -> Self {
        self.children = children;
        self
    }
}

/// Complete deterministic snapshot of the live GPUI browser chrome.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChromeTreeSnapshot {
    pub schema_version: u32,
    pub source: &'static str,
    pub window: ChromeWindowInfo,
    pub layout: ChromeLayoutSummary,
    pub overlays: ChromeOverlaySnapshot,
    pub tabs: Vec<ChromeTabSummary>,
    pub root: ChromeNode,
}

fn presentation_label(p: PanelPresentation) -> &'static str {
    match p {
        PanelPresentation::Closed => "closed",
        PanelPresentation::Docked => "docked",
        PanelPresentation::Overlay => "overlay",
        PanelPresentation::Maximized => "maximized",
    }
}

fn focus_region_label(region: FocusRegion) -> &'static str {
    match region {
        FocusRegion::LeftRail => "left_rail",
        FocusRegion::Page => "page",
        FocusRegion::RightPanel => "right_panel",
    }
}

fn overlay_kind_label(kind: OverlayKind) -> &'static str {
    match kind {
        OverlayKind::Palette => "palette",
        OverlayKind::Dialog => "dialog",
        OverlayKind::PrivateReadingConsent => "private_reading_consent",
        OverlayKind::PasskeyModal => "passkey_modal",
        OverlayKind::VaultPicker => "vault_picker",
        OverlayKind::TrustModal => "trust_modal",
        OverlayKind::Archive => "archive",
        OverlayKind::TabOverview => "tab_overview",
        OverlayKind::Settings => "settings",
        OverlayKind::ShortcutGuide => "shortcut_guide",
        OverlayKind::WorkspaceDropdown => "workspace_dropdown",
        OverlayKind::DownloadPopover => "download_popover",
        OverlayKind::MediaPopover => "media_popover",
        OverlayKind::ContextMenu => "context_menu",
    }
}

/// Capture a deterministic structured JSON snapshot of the live GPUI `Shell`.
pub(crate) fn capture_chrome_tree(
    shell: &Shell,
    window: &Window,
    cx: &Context<Shell>,
    include_tabs: bool,
) -> ChromeTreeSnapshot {
    let layout = shell.chrome_layout(window);
    let viewport = window.viewport_size();
    let win_w = f32::from(viewport.width);
    let win_h = f32::from(viewport.height);
    let scale_factor = window.scale_factor();

    let window_id = shell.controller.window_id().to_string();
    let workspace_id = shell
        .controller
        .active_workspace_id()
        .map(|id| id.to_string())
        .unwrap_or_default();
    let workspace_name = shell.controller.workspace_chip_label();
    let is_private_ws = shell.controller.is_private_workspace_active();
    let active_tab_id = shell.controller.active_tab_id();
    let split = shell.controller.active_split();

    let window_mode_str = match shell.window_mode {
        crate::WindowMode::Browser => "browser",
        crate::WindowMode::App => "app",
        crate::WindowMode::Peek => "peek",
        crate::WindowMode::Pip => "pip",
    };
    let app_id = shell
        .app_launch
        .as_ref()
        .map_or(shell.window_mode.app_id(), |a| a.id.as_str())
        .to_owned();

    let top_bar_rect = ChromeRectSnapshot {
        x: 0.0,
        y: 0.0,
        width: win_w,
        height: if layout.top_bar_visible {
            layout.top_bar_height
        } else {
            0.0
        },
    };
    let left_rail_rect = layout
        .rail_presentation
        .is_open()
        .then_some(ChromeRectSnapshot {
            x: 0.0,
            y: top_bar_rect.height,
            width: layout.effective_rail_width,
            height: (win_h - top_bar_rect.height).max(0.0),
        });
    let right_panel_rect = layout.right_panel_rect.map(ChromeRectSnapshot::from);
    let page_rect = ChromeRectSnapshot::from(layout.page_bounds);
    let right_panel_tab = shell
        .right_panel
        .open
        .then(|| shell.right_panel.active_surface.label().to_owned());

    let tab_ids: Vec<omasium_core::TabId> = shell
        .controller
        .state()
        .window(shell.controller.window_id())
        .map(|w| w.tabs.clone())
        .unwrap_or_default();
    let mut tab_summaries = Vec::with_capacity(if include_tabs { tab_ids.len() } else { 0 });
    let mut rail_tab_nodes = Vec::with_capacity(tab_ids.len());

    for tid in &tab_ids {
        let Some(tab) = shell.controller.tab(*tid) else {
            continue;
        };
        let tid = *tid;
        let is_active = Some(tid) == active_tab_id;
        let reader_active = shell.reader_tabs.contains_key(&tid);
        let origin = omasium_automation::redact_url_origin(&tab.current_url);
        let loading = tab.view_id.map_or(tab.is_loading, |vid| {
            shell.controller.view_nav_state(vid).is_loading
        });
        let split_pane = split.as_ref().and_then(|sp| {
            if sp.primary == tid {
                Some("primary".to_owned())
            } else if sp.secondary == tid {
                Some("secondary".to_owned())
            } else {
                None
            }
        });
        if include_tabs {
            let agent_badge = shell.agent_tab_badge(tid);
            tab_summaries.push(ChromeTabSummary {
                tab_id: tid.to_string(),
                title: tab.title.clone(),
                url: tab.current_url.clone(),
                origin,
                active: is_active,
                pinned: tab.pin_id.is_some(),
                loading,
                reader_mode: reader_active,
                is_private: tab.is_private,
                muted: tab
                    .view_id
                    .is_some_and(|vid| shell.controller.view_audio_state(vid).muted),
                audible: tab.lifecycle.audible,
                split_pane,
                agent_controlled: agent_badge.is_some(),
                agent_label: agent_badge.map(|b| b.client_label),
            });
        }
        rail_tab_nodes.push(
            ChromeNode::new(format!("rail-tab-{tid}"), "tab", Some(tab.title.clone()))
                .with_selected(is_active)
                .with_value(Some(tab.current_url.clone())),
        );
    }

    let address_value = shell.address.read(cx).value().to_string();
    let address_focused = shell.address.focus_handle(cx).is_focused(window);
    let active_reader = active_tab_id.is_some_and(|tid| shell.reader_tabs.contains_key(&tid));

    let mut topbar_children = vec![
        ChromeNode::new(
            "topbar-rail-toggle",
            "button",
            Some("Toggle Left Rail".into()),
        )
        .with_bounds(ChromeRectSnapshot::from(layout.rail_toggle_rect))
        .with_selected(layout.rail_presentation.is_open())
        .with_checked(layout.rail_presentation.is_open())
        .with_expanded(layout.rail_presentation.is_open()),
        ChromeNode::new("topbar-address", "textbox", Some("Address Bar".into()))
            .with_focused(address_focused)
            .with_value(Some(address_value)),
        ChromeNode::new(
            "topbar-reader-toggle",
            "button",
            Some("Toggle Reader Mode".into()),
        )
        .with_selected(active_reader)
        .with_checked(active_reader),
        ChromeNode::new(
            "topbar-right-panel-toggle",
            "button",
            Some("Toggle Right Panel".into()),
        )
        .with_bounds(ChromeRectSnapshot::from(layout.right_panel_toggle_rect))
        .with_selected(shell.right_panel.open)
        .with_checked(shell.right_panel.open)
        .with_expanded(shell.right_panel.open),
    ];
    if shell.chrome.overlay == Some(OverlayKind::Settings) {
        topbar_children.push(
            ChromeNode::new("topbar-settings", "button", Some("Settings".into()))
                .with_selected(true),
        );
    }

    let mut root_children = Vec::new();
    if layout.top_bar_visible {
        root_children.push(
            ChromeNode::new("topbar", "toolbar", Some("Top Chrome Bar".into()))
                .with_bounds(top_bar_rect)
                .with_children(topbar_children),
        );
    }

    if let Some(rail_bounds) = left_rail_rect {
        let rail_node = ChromeNode::new(
            "left-rail",
            "navigation",
            Some(format!("Workspace · {workspace_name}")),
        )
        .with_bounds(rail_bounds)
        .with_focused(shell.focus_region == FocusRegion::LeftRail)
        .with_expanded(true)
        .with_value(Some(workspace_name.clone()))
        .with_children(rail_tab_nodes);
        root_children.push(rail_node);
    }

    let mut viewport_children = Vec::new();
    if let Some(tid) = active_tab_id {
        if shell.reader_tabs.contains_key(&tid) {
            viewport_children.push(
                ChromeNode::new("reader-view", "article", Some("Reader Mode".into()))
                    .with_bounds(page_rect)
                    .with_selected(true),
            );
        } else {
            viewport_children.push(
                ChromeNode::new("web-surface", "document", Some("Active Page".into()))
                    .with_bounds(page_rect)
                    .with_value(Some(tid.to_string())),
            );
        }
    }
    if shell.find_bar.open {
        let query = shell.find_input.read(cx).value().to_string();
        viewport_children.push(
            ChromeNode::new("find-bar", "search", Some("Find in Page".into()))
                .with_focused(shell.find_input.focus_handle(cx).is_focused(window))
                .with_value(Some(query)),
        );
    }
    if shell.devtools_drawer.is_some() {
        viewport_children.push(ChromeNode::new(
            "devtools-drawer",
            "region",
            Some("Developer Tools".into()),
        ));
    }

    root_children.push(
        ChromeNode::new("page-viewport", "region", Some("Page Viewport".into()))
            .with_bounds(page_rect)
            .with_focused(shell.focus_region == FocusRegion::Page)
            .with_value(active_tab_id.map(|id| id.to_string()))
            .with_children(viewport_children),
    );

    if let Some(panel_bounds) = right_panel_rect {
        let mut panel_children = Vec::new();
        if shell.right_panel.active_surface == RightPanelSurface::Tab(PanelTab::Agent) {
            let status_label = match shell.agent_tab.status() {
                AgentStatus::Idle => "idle",
                AgentStatus::Unavailable { .. } => "unavailable",
                AgentStatus::Running { .. } => "running",
                AgentStatus::Exited { .. } => "exited",
            };
            panel_children.push(
                ChromeNode::new(
                    "agent-terminal",
                    "terminal",
                    Some("Embedded Agent Terminal".into()),
                )
                .with_focused(shell.agent_focus.is_focused(window))
                .with_value(Some(status_label.to_owned())),
            );
        }
        root_children.push(
            ChromeNode::new(
                "right-panel",
                "complementary",
                Some(format!(
                    "Right Panel · {}",
                    shell.right_panel.active_surface.label()
                )),
            )
            .with_bounds(panel_bounds)
            .with_focused(shell.focus_region == FocusRegion::RightPanel)
            .with_expanded(true)
            .with_value(right_panel_tab.clone())
            .with_children(panel_children),
        );
    }

    if let Some(overlay) = shell.chrome.overlay {
        let label = overlay_kind_label(overlay);
        root_children.push(
            ChromeNode::new(format!("overlay-{label}"), "dialog", Some(label.to_owned()))
                .with_selected(true),
        );
    }

    let root = ChromeNode::new(
        "window-root",
        "window",
        Some(format!("Omasium · {workspace_name}")),
    )
    .with_bounds(ChromeRectSnapshot {
        x: 0.0,
        y: 0.0,
        width: win_w,
        height: win_h,
    })
    .with_focused(true)
    .with_children(root_children);

    ChromeTreeSnapshot {
        schema_version: CHROME_TREE_SCHEMA_VERSION,
        source: "gpui_live",
        window: ChromeWindowInfo {
            window_id,
            window_mode: window_mode_str.to_owned(),
            app_id,
            workspace_id,
            workspace_name,
            is_private_workspace: is_private_ws,
            width: win_w,
            height: win_h,
            scale_factor,
            focus_region: focus_region_label(shell.focus_region).to_owned(),
            active_tab_id: active_tab_id.map(|id| id.to_string()),
            tab_count: tab_ids.len(),
            split_active: split.is_some(),
        },
        layout: ChromeLayoutSummary {
            top_bar: top_bar_rect,
            left_rail: left_rail_rect,
            left_rail_presentation: presentation_label(layout.rail_presentation).to_owned(),
            page_bounds: page_rect,
            right_panel: right_panel_rect,
            right_panel_presentation: presentation_label(layout.right_panel_presentation)
                .to_owned(),
            right_panel_tab,
            ultra_narrow: win_w <= ULTRA_NARROW_WINDOW_WIDTH,
        },
        overlays: ChromeOverlaySnapshot {
            active_overlay: shell
                .chrome
                .overlay
                .map(|o| overlay_kind_label(o).to_owned()),
            find_bar_open: shell.find_bar.open,
            devtools_open: shell.devtools_drawer.is_some(),
            passkey_modal: shell.passkey_session.is_some(),
            vault_picker: shell.vault_session.is_some(),
            permission_prompts: shell.pending_permissions.len()
                + shell.pending_external_protocols.len(),
            before_unload_prompt: shell.pending_before_unload.is_some(),
            private_step_active: shell.is_private_step_active(),
            context_menu_open: shell.chrome.context_menu.is_some(),
            toast: shell.chrome.toast_message.clone(),
        },
        tabs: tab_summaries,
        root,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_tree_snapshot_serializes_deterministic_hierarchy_and_bounds() {
        let root = ChromeNode::new("window-root", "window", Some("Omasium · Main".into()))
            .with_bounds(ChromeRectSnapshot {
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 800.0,
            })
            .with_focused(true)
            .with_children(vec![
                ChromeNode::new("topbar", "toolbar", Some("Top Chrome Bar".into())).with_bounds(
                    ChromeRectSnapshot {
                        x: 0.0,
                        y: 0.0,
                        width: 1280.0,
                        height: 30.0,
                    },
                ),
                ChromeNode::new("left-rail", "navigation", Some("Workspace · Main".into()))
                    .with_bounds(ChromeRectSnapshot {
                        x: 0.0,
                        y: 30.0,
                        width: 232.0,
                        height: 770.0,
                    })
                    .with_expanded(true),
            ]);

        let snap = ChromeTreeSnapshot {
            schema_version: CHROME_TREE_SCHEMA_VERSION,
            source: "gpui_live",
            window: ChromeWindowInfo {
                window_id: "win_01TEST".into(),
                window_mode: "browser".into(),
                app_id: "omasium".into(),
                workspace_id: "ws_01TEST".into(),
                workspace_name: "Main".into(),
                is_private_workspace: false,
                width: 1280.0,
                height: 800.0,
                scale_factor: 2.0,
                focus_region: "page".into(),
                active_tab_id: Some("tab_01TEST".into()),
                tab_count: 1,
                split_active: false,
            },
            layout: ChromeLayoutSummary {
                top_bar: ChromeRectSnapshot {
                    x: 0.0,
                    y: 0.0,
                    width: 1280.0,
                    height: 30.0,
                },
                left_rail: Some(ChromeRectSnapshot {
                    x: 0.0,
                    y: 30.0,
                    width: 232.0,
                    height: 770.0,
                }),
                left_rail_presentation: "docked".into(),
                page_bounds: ChromeRectSnapshot {
                    x: 232.0,
                    y: 30.0,
                    width: 1048.0,
                    height: 770.0,
                },
                right_panel: None,
                right_panel_presentation: "closed".into(),
                right_panel_tab: None,
                ultra_narrow: false,
            },
            overlays: ChromeOverlaySnapshot {
                active_overlay: None,
                find_bar_open: false,
                devtools_open: false,
                passkey_modal: false,
                vault_picker: false,
                permission_prompts: 0,
                before_unload_prompt: false,
                private_step_active: false,
                context_menu_open: false,
                toast: None,
            },
            tabs: vec![ChromeTabSummary {
                tab_id: "tab_01TEST".into(),
                title: "Journal".into(),
                url: "omasium://journal/".into(),
                origin: "omasium://journal".into(),
                active: true,
                pinned: false,
                loading: false,
                reader_mode: false,
                is_private: false,
                muted: false,
                audible: false,
                split_pane: None,
                agent_controlled: false,
                agent_label: None,
            }],
            root,
        };

        let val = serde_json::to_value(&snap).expect("serialize chrome tree");
        assert_eq!(val["schema_version"], CHROME_TREE_SCHEMA_VERSION);
        assert_eq!(val["source"], "gpui_live");
        assert_eq!(val["root"]["id"], "window-root");
        assert_eq!(val["root"]["children"][0]["id"], "topbar");
        assert_eq!(val["root"]["children"][1]["expanded"], true);
        assert_eq!(val["layout"]["page_bounds"]["width"], 1048.0);
    }
}

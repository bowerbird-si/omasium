//! Mixed ranked search & command palette (`Ctrl+K` / `Ctrl+Shift+P`, `BWB-1504`–`BWB-1506`,
//! `docs/plan.md`, `docs/right-panel.md` §4).
//!
//! Features:
//! - Empty query keeps the 4 compiled local fixture pages (`Journal`, `Draft`,
//!   `Geometry`, `Controls`) at rows `0..4` so `scripts/input-smoke` (`Down, Down, Return`
//!   -> `omasium://geometry/`) stays 100% deterministic.
//! - Mixed search puts explicit literal URL navigation OR clearly labelled Web Search
//!   first, followed by open tabs, pins, Saved bookmarks, Reading list, owner-only Notes,
//!   Visited history, and matching `omasium-protocol` commands — every row shows an
//!   explicit Enter action label.
//! - `>` prefix narrows strictly to commands (backed by `omasium-protocol::ActionCatalog`,
//!   built-in shell actions like `Copy address` & `Add selection to note`, and Lua user commands).
//! - `@` prefix narrows strictly to agents (embedded Omarchy default agent + any connected
//!   external CLI sessions).

use std::cell::Cell;

use gpui::accesskit::Action as A11yActionKind;
use gpui::{
    AnyElement, App, Context, Entity, KeyDownEvent, MouseButton, MouseDownEvent, RenderOnce, Role,
    ScrollHandle, SharedString, Window, div, prelude::*, px, rgb,
};
use gpui_base::input::{Input as SearchInput, InputState};
use omasium::Route;
use omasium_config::OmasiumConfig;
use omasium_core::{PinId, TabId, Ulid};
use omasium_notes::{NoteAccessContext, NoteSummaryScope, NotesStore};
use omasium_protocol::ActionCatalog;
use omasium_store::{BookmarkRecord, NoteMetaRecord, ReadingItemRecord, Store};

use crate::{Shell, Theme};

use super::cef_engine::{Page, ShellController};
use super::icons::{Icon, icon_svg, render_site_favicon};
use super::origin::{classify_origin, tab_display_label};
use super::views::{palette_local_pages, pointer_button};

/// Maximum rows displayed in the palette list to keep keyboard traversal crisp.
pub const MAX_PALETTE_RESULTS: usize = 18;

/// Active query mode parsed from the palette input prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteMode {
    /// Mixed ranked search across navigation, tabs, pins, Saved, Read, Notes, Visited & commands.
    Mixed,
    /// `>` prefix (or `Ctrl+Shift+P`): commands only.
    Commands,
    /// `@` prefix: agents only.
    Agents,
}

/// Visual/semantic category for a palette result row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteItemKind {
    NavigateUrl,
    WebSearch,
    LocalFixture,
    OpenTab,
    Pin,
    Bookmark,
    ReadingItem,
    Note,
    Visited,
    Command,
    Agent,
}

impl PaletteItemKind {
    #[must_use]
    #[allow(dead_code)]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::NavigateUrl => "URL",
            Self::WebSearch => "Search",
            Self::LocalFixture => "Page",
            Self::OpenTab => "Tab",
            Self::Pin => "Pin",
            Self::Bookmark => "Saved",
            Self::ReadingItem => "Read",
            Self::Note => "Note",
            Self::Visited => "Visited",
            Self::Command => "Command",
            Self::Agent => "Agent",
        }
    }

    #[must_use]
    pub const fn enter_label(self) -> &'static str {
        match self {
            Self::NavigateUrl => "Open URL ↵",
            Self::WebSearch => "Search web ↵",
            Self::LocalFixture => "Open page ↵",
            Self::OpenTab => "Switch tab ↵",
            Self::Pin => "Open pin ↵",
            Self::Bookmark => "Open saved ↵",
            Self::ReadingItem => "Read offline ↵",
            Self::Note => "Open note ↵",
            Self::Visited => "Open visit ↵",
            Self::Command => "Run command ↵",
            Self::Agent => "Open Agent ↵",
        }
    }

    #[must_use]
    pub const fn short_verb(self) -> &'static str {
        match self {
            Self::NavigateUrl
            | Self::LocalFixture
            | Self::Pin
            | Self::Bookmark
            | Self::Note
            | Self::Visited
            | Self::Agent => "Open",
            Self::WebSearch => "Search web",
            Self::OpenTab => "Switch",
            Self::ReadingItem => "Read",
            Self::Command => "Run",
        }
    }

    #[must_use]
    pub const fn section_title(self) -> Option<&'static str> {
        match self {
            Self::NavigateUrl | Self::WebSearch => None,
            Self::LocalFixture => Some("Local pages"),
            Self::OpenTab
            | Self::Pin
            | Self::Bookmark
            | Self::ReadingItem
            | Self::Note
            | Self::Visited => Some("Tabs & memory"),
            Self::Command => Some("Commands"),
            Self::Agent => Some("Agents"),
        }
    }
}

/// Action dispatched when the user activates a palette row with `Enter` or click.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    Navigate(Page),
    ActivateTab(TabId),
    ActivatePin(PinId),
    OpenReadingItem {
        id: Ulid,
        url: String,
        title: String,
        file_path: String,
    },
    OpenNote {
        file_path: String,
        canonical_url: Option<String>,
        is_workspace: bool,
    },
    RunCommand(String),
    MoveActiveTabToWorkspace(usize),
    OpenAgentTab,
}

/// Single ranked row shown in the `Ctrl+K` / `Ctrl+Shift+P` palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteItem {
    pub kind: PaletteItemKind,
    pub title: String,
    pub subtitle: String,
    pub enter_label: &'static str,
    pub shortcut: Option<String>,
    pub action: PaletteAction,
    pub score: i32,
}

/// Open tab entry snapshot fed into palette ranking.
#[derive(Clone, Debug)]
pub struct PaletteTabInput {
    pub id: TabId,
    pub title: String,
    pub url: String,
    pub host: String,
    pub is_active: bool,
}

/// Pin entry snapshot fed into palette ranking.
#[derive(Clone, Debug)]
pub struct PalettePinInput {
    pub id: PinId,
    pub title: String,
    pub url: String,
}

/// Connected external CLI agent session snapshot (empty when unconnected).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedAgentSession {
    pub id: String,
    pub label: String,
    pub origin: String,
    pub tab_id: Option<TabId>,
}

/// Pure data snapshot used to rank palette results without GPUI handles.
#[derive(Clone, Debug, Default)]
pub struct PaletteSources {
    pub reading_matches: std::collections::BTreeSet<Ulid>,
    pub note_matches: std::collections::BTreeSet<Ulid>,
    pub visited_matches: std::collections::BTreeSet<String>,
    pub open_tabs: Vec<PaletteTabInput>,
    pub pins: Vec<PalettePinInput>,
    pub bookmarks: Vec<BookmarkRecord>,
    pub reading_items: Vec<ReadingItemRecord>,
    pub notes_meta: Vec<NoteMetaRecord>,
    pub disk_notes: Vec<(String, String, bool)>, // (title, file_path, is_workspace)
    pub recent_visits: Vec<(String, String, String)>, // (url, title, host)
    pub search_url_template: String,
    pub default_agent_name: Option<String>,
    pub other_workspaces: Vec<(usize, String)>,
    pub is_private_workspace: bool,
    pub is_split_active: bool,
    pub connected_agents: Vec<ConnectedAgentSession>,
    pub user_commands: Vec<(String, String)>, // (action_id, title)
}

impl PaletteSources {
    /// Search only the human palette, using the same literal query parser as Archive.
    pub fn match_local_bodies(&mut self, raw: &str, controller: &ShellController) {
        let (mode, query) = parse_palette_query(raw);
        if self.is_private_workspace || mode != PaletteMode::Mixed || query.len() > 512 {
            return;
        }
        let Some(store) = controller.store() else {
            return;
        };
        let Some(fts) = super::archive::sanitize_fts5_query(query) else {
            return;
        };
        if let Ok(hits) = store.search_reading_list(&fts, 24) {
            self.reading_matches.extend(hits.into_iter().map(|h| h.id));
        }
        if let Ok(hits) = store.search_notes(&fts, 24) {
            self.note_matches.extend(hits.into_iter().map(|h| h.id));
        }
        if let Ok(hits) = store.search_visited(&fts, Some(controller.active_profile_id()), 40) {
            for hit in hits {
                let url = hit.url_or_scope;
                if self.visited_matches.insert(url.clone())
                    && !self.recent_visits.iter().any(|(u, _, _)| u == &url)
                {
                    self.recent_visits.push((url, hit.title, String::new()));
                }
            }
        }
    }

    /// Gather live palette sources from controller, SQLite store, notes store, and config.
    #[must_use]
    pub fn collect(
        controller: &ShellController,
        aux_store: Option<&Store>,
        notes_store: &NotesStore,
        config: &OmasiumConfig,
        default_agent_name: Option<String>,
        connected_agents: Vec<ConnectedAgentSession>,
    ) -> Self {
        let active_tab_id = controller.active_tab_id();
        let open_tabs = controller
            .state()
            .window(controller.window_id())
            .map(|w| {
                w.tabs
                    .iter()
                    .filter_map(|&tid| {
                        let tab = controller.tab(tid)?;
                        Some(PaletteTabInput {
                            id: tid,
                            title: tab_display_label(&tab.title, &tab.current_url),
                            url: tab.current_url.clone(),
                            host: classify_origin(&tab.current_url).host,
                            is_active: active_tab_id == Some(tid),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let pins = controller
            .rail_entries()
            .into_iter()
            .filter_map(|entry| match entry {
                omasium_core::RailEntry::Pin(pin_id) => {
                    let pin = controller.pin(pin_id)?;
                    Some(PalettePinInput {
                        id: pin_id,
                        title: tab_display_label(&pin.title, &pin.current_url),
                        url: pin.current_url.clone(),
                    })
                }
                _ => None,
            })
            .collect();

        let mut bookmarks = aux_store
            .and_then(|s| s.list_bookmarks().ok())
            .unwrap_or_else(|| controller.saved_bookmarks());
        bookmarks.retain(|b| b.profile_id == controller.active_profile_id());
        let reading_items = aux_store
            .and_then(|s| s.list_reading_items().ok())
            .unwrap_or_else(|| controller.reading_items());
        let notes_meta = aux_store
            .and_then(|s| s.list_notes_meta().ok())
            .unwrap_or_else(|| controller.notes_meta());

        let disk_notes = notes_store
            .list_notes(&NoteAccessContext::local_owner())
            .unwrap_or_default()
            .into_iter()
            .map(|summary| {
                let is_ws = matches!(summary.scope, NoteSummaryScope::Workspace { .. });
                let title = summary
                    .title_hint
                    .unwrap_or_else(|| summary.file_name.clone());
                (title, summary.path.display().to_string(), is_ws)
            })
            .collect();

        let recent_visits = controller.recent_visits(40);
        let user_commands = config
            .commands
            .iter()
            .map(|(name, cmd)| (format!("user.{name}"), cmd.title.clone()))
            .collect();
        let other_workspaces = controller
            .workspace_items()
            .into_iter()
            .filter(|w| !w.is_active)
            .map(|w| (w.index, w.name))
            .collect();
        let is_private_workspace = controller.is_private_workspace_active();
        let is_split_active = controller.active_split().is_some();

        Self {
            reading_matches: Default::default(),
            note_matches: Default::default(),
            visited_matches: Default::default(),
            open_tabs,
            pins,
            bookmarks,
            reading_items,
            notes_meta,
            disk_notes,
            recent_visits,
            search_url_template: config.browsing.search_url.clone(),
            default_agent_name,
            other_workspaces,
            is_private_workspace,
            is_split_active,
            connected_agents,
            user_commands,
        }
    }
}

/// Detect the active palette mode and strip any leading `>` or `@` sigil.
#[must_use]
pub fn parse_palette_query(raw: &str) -> (PaletteMode, &str) {
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix('>') {
        (PaletteMode::Commands, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix('@') {
        (PaletteMode::Agents, rest.trim())
    } else {
        (PaletteMode::Mixed, trimmed.trim())
    }
}

/// Distinguish a literal navigable URL (`omasium://`, `http(s)://`, domain, or localhost)
/// from a plain web search query (`docs/plan.md`).
#[must_use]
pub fn classify_literal_url(query: &str) -> Option<Page> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    for builtin in [Page::Start, Page::About, Page::SurfaceTest] {
        let addr = builtin.address();
        if trimmed == addr || addr.strip_suffix('/') == Some(trimmed) {
            return Some(builtin);
        }
    }
    for local in [
        Route::Journal,
        Route::Draft,
        Route::Geometry,
        Route::Controls,
    ] {
        let addr = local.url();
        if trimmed == addr || addr.strip_suffix('/') == Some(trimmed) {
            return Some(Page::Web(local));
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Route::resolve_navigable(trimmed).map(Page::Web);
    }
    if lower == "localhost"
        || lower.starts_with("localhost:")
        || lower.starts_with("localhost/")
        || lower.starts_with("127.0.0.1")
        || lower.starts_with("[::1]")
    {
        return Page::resolve(trimmed);
    }
    // Bare domain like `github.com/omarchy/shell` or `docs.rs`: contains a dot and valid host suffix.
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or(trimmed);
    let host = authority
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(authority);
    if let Some((left, right)) = host.rsplit_once('.')
        && !left.is_empty()
        && right.len() >= 2
        && !host.starts_with('.')
        && !host.contains("..")
        && (right.bytes().all(|b| b.is_ascii_alphabetic())
            || host.split('.').all(|part| part.parse::<u8>().is_ok()))
    {
        return Page::resolve(trimmed);
    }
    None
}

/// Build an explicit web search URL from the configured `browsing.search_url` template.
#[must_use]
pub fn build_web_search_page(query: &str, search_url_template: &str) -> Page {
    Page::Web(Route::search(query, search_url_template))
}

/// Deterministic fuzzy/prefix/substring match score (higher is better, `None` = no match).
#[must_use]
pub fn score_match(query: &str, primary: &str, secondary: &str) -> Option<i32> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Some(10);
    }
    let p = primary.to_ascii_lowercase();
    let s = secondary.to_ascii_lowercase();

    if p == q {
        return Some(1000);
    }
    if p.starts_with(&q) {
        return Some(850 - (p.len().min(200) as i32));
    }
    if let Some(pos) = p.find(&q) {
        let word_boundary = pos == 0
            || p.as_bytes()
                .get(pos - 1)
                .is_some_and(|b| !b.is_ascii_alphanumeric());
        return Some((if word_boundary { 700 } else { 560 }) - (pos.min(120) as i32));
    }
    if s.starts_with(&q) {
        return Some(520);
    }
    if let Some(pos) = s.find(&q) {
        return Some(440 - (pos.min(120) as i32));
    }

    // Multi-word AND token match across primary + secondary.
    let combined = format!("{p} {s}");
    let tokens: Vec<&str> = q.split_whitespace().collect();
    if tokens.len() > 1 && tokens.iter().all(|t| combined.contains(t)) {
        return Some(380);
    }

    // Ordered character subsequence match on primary.
    let mut chars = q.chars().filter(|c| !c.is_whitespace());
    let mut current = chars.next()?;
    let mut matched = 0i32;
    for ch in p.chars() {
        if ch == current {
            matched += 1;
            match chars.next() {
                Some(next) => current = next,
                None => return Some(220 + matched * 4),
            }
        }
    }
    None
}

struct ShellCommandDef {
    id: &'static str,
    title: &'static str,
    subtitle: &'static str,
    shortcut: Option<&'static str>,
}

const SHELL_COMMANDS: &[ShellCommandDef] = &[
    ShellCommandDef {
        id: "page.copy_address",
        title: "Copy address",
        subtitle: "Copy current page URL",
        shortcut: Some("Ctrl+Shift+C"),
    },
    ShellCommandDef {
        id: "page.typeface",
        title: "Cycle typeface",
        subtitle: "Sans, Serif or Mono for Reader or the styled page",
        shortcut: None,
    },
    ShellCommandDef {
        id: "styler.toggle",
        title: "Toggle Styler",
        subtitle: "Apply the Omarchy palette to the live website",
        shortcut: None,
    },
    ShellCommandDef {
        id: "reader.refresh",
        title: "Refresh Reader",
        subtitle: "Capture the current live page again",
        shortcut: None,
    },
    ShellCommandDef {
        id: "reader.toggle",
        title: "Toggle Reader Mode",
        subtitle: "Read current page without clutter",
        shortcut: Some("Ctrl+Alt+R"),
    },
    ShellCommandDef {
        id: "reader.view",
        title: "Toggle Raw Markdown",
        subtitle: "Switch between formatted reader and Markdown",
        shortcut: Some("Ctrl+Alt+M"),
    },
    ShellCommandDef {
        id: "page.copy_markdown",
        title: "Copy as Markdown",
        subtitle: "Copy page content as Markdown",
        shortcut: Some("Ctrl+Shift+M"),
    },
    ShellCommandDef {
        id: "note.open",
        title: "Open Note",
        subtitle: "Open note for this page or workspace",
        shortcut: Some("Ctrl+Alt+N"),
    },
    ShellCommandDef {
        id: "note.append_selection",
        title: "Add selection to note",
        subtitle: "Append copied quote and source link to note",
        shortcut: None,
    },
    ShellCommandDef {
        id: "panel.open:agent",
        title: "Open Agent",
        subtitle: "Open coding agent terminal in right panel",
        shortcut: Some("Ctrl+Alt+A"),
    },
    ShellCommandDef {
        id: "panel.maximize",
        title: "Maximize right panel",
        subtitle: "Expand right panel across window width",
        shortcut: Some("Ctrl+Alt+E"),
    },
    ShellCommandDef {
        id: "panel.toggle",
        title: "Toggle right panel",
        subtitle: "Show or hide the right panel",
        shortcut: Some("Ctrl+Alt+B"),
    },
    ShellCommandDef {
        id: "reading_list.save",
        title: "Save to Reading List",
        subtitle: "Save page offline for later reading",
        shortcut: Some("Ctrl+Alt+D"),
    },
    ShellCommandDef {
        id: "reading_list.open",
        title: "Open Reading List",
        subtitle: "View saved offline articles",
        shortcut: Some("Ctrl+Shift+L"),
    },
    ShellCommandDef {
        id: "panel.open:saved",
        title: "Open Saved bookmarks",
        subtitle: "Search saved bookmarks",
        shortcut: None,
    },
    ShellCommandDef {
        id: "panel.open:about",
        title: "Open Tab details",
        subtitle: "Page details, Shield status, and Reader outline",
        shortcut: None,
    },
    ShellCommandDef {
        id: "bookmark.add",
        title: "Save bookmark",
        subtitle: "Save or remove current page from bookmarks",
        shortcut: Some("Ctrl+D"),
    },
    ShellCommandDef {
        id: "archive.visited",
        title: "Open History",
        subtitle: "Browse visited pages",
        shortcut: Some("Ctrl+H"),
    },
    ShellCommandDef {
        id: "archive.downloads",
        title: "Open Downloads",
        subtitle: "Browse recent downloads",
        shortcut: Some("Ctrl+J"),
    },
    ShellCommandDef {
        id: "overview.toggle",
        title: "Tab Overview",
        subtitle: "View all open tabs in a grid",
        shortcut: Some("Ctrl+Shift+A"),
    },
    ShellCommandDef {
        id: "workspace.switch",
        title: "Switch workspace",
        subtitle: "Switch workspace or profile",
        shortcut: Some("Ctrl+Shift+J"),
    },
    ShellCommandDef {
        id: "workspace.new",
        title: "New workspace",
        subtitle: "Create and switch to a new workspace",
        shortcut: None,
    },
    ShellCommandDef {
        id: "rail.toggle",
        title: "Toggle sidebar",
        subtitle: "Show or hide the tab sidebar",
        shortcut: Some("Ctrl+Shift+B"),
    },
    ShellCommandDef {
        id: "pin.toggle",
        title: "Pin active tab",
        subtitle: "Pin or unpin the current tab",
        shortcut: None,
    },
    ShellCommandDef {
        id: "tab.open",
        title: "New tab",
        subtitle: "Open a new browser tab",
        shortcut: Some("Ctrl+T"),
    },
    ShellCommandDef {
        id: "tab.close",
        title: "Close tab",
        subtitle: "Close the current tab",
        shortcut: Some("Ctrl+W"),
    },
    ShellCommandDef {
        id: "tab.reload",
        title: "Reload page",
        subtitle: "Reload the current tab",
        shortcut: Some("Ctrl+R"),
    },
    ShellCommandDef {
        id: "media.mute",
        title: "Mute / Unmute active tab",
        subtitle: "Toggle live audio mute on the focused tab",
        shortcut: Some("Alt+Shift+M"),
    },
    ShellCommandDef {
        id: "vault.autofill",
        title: "Vault: Autofill login",
        subtitle: "Open zero-storage GPUI Vault picker for this origin",
        shortcut: Some("Ctrl+Shift+\\"),
    },
    ShellCommandDef {
        id: "supervision.lend_tab",
        title: "Agent: Lend this tab (read-only)",
        subtitle: "Preview redacted text and share one-shot or 10-minute loan with an external agent",
        shortcut: None,
    },
    ShellCommandDef {
        id: "supervision.review_access",
        title: "Agent: Review agent approvals",
        subtitle: "Review and clear saved and temporary permissions for local agents",
        shortcut: None,
    },
    ShellCommandDef {
        id: "supervision.private_handoff",
        title: "Agent: Enter Private Hand-off",
        subtitle: "Suspend all external agent commands and capture during login, 2FA, or payment",
        shortcut: None,
    },
    ShellCommandDef {
        id: "supervision.disconnect_all",
        title: "Agent: Disconnect all external sessions",
        subtitle: "Stop connected agents and forget all saved approvals across profiles",
        shortcut: None,
    },
    ShellCommandDef {
        id: "memory.freeze_idle",
        title: "Memory: Freeze idle tabs now",
        subtitle: "Freeze unprotected background tabs (T2 -> T3, zero reload wake)",
        shortcut: None,
    },
    ShellCommandDef {
        id: "memory.preset.light",
        title: "Memory: Preset Light",
        subtitle: "Aggressive RAM reclamation tuned for 8 GiB hosts",
        shortcut: None,
    },
    ShellCommandDef {
        id: "memory.preset.balanced",
        title: "Memory: Preset Balanced",
        subtitle: "Balanced RAM preset tuned for 16 GiB laptops",
        shortcut: None,
    },
    ShellCommandDef {
        id: "memory.preset.performance",
        title: "Memory: Preset Performance",
        subtitle: "Generous live-tab headroom for 32 GiB+ workstations",
        shortcut: None,
    },
    ShellCommandDef {
        id: "extensions.manage",
        title: "Extensions: Manage profile extensions",
        subtitle: "Install, pin (max 2), and inspect MV3 extensions in About",
        shortcut: None,
    },
    ShellCommandDef {
        id: "shield.zap",
        title: "Element Zapper (Shield)",
        subtitle: "Open About tab Element Zapper to hide CSS selectors permanently",
        shortcut: None,
    },
    ShellCommandDef {
        id: "bookmarks.import_html",
        title: "Import bookmarks",
        subtitle: "Choose HTML, Chromium Bookmarks or Firefox places.sqlite",
        shortcut: None,
    },
    ShellCommandDef {
        id: "bookmarks.undo_import",
        title: "Undo last bookmark import",
        subtitle: "Restore the preceding bookmarks in this profile and window",
        shortcut: None,
    },
    ShellCommandDef {
        id: "bookmarks.export_html",
        title: "Export Bookmarks HTML (Netscape)",
        subtitle: "Export Saved bookmarks and pins to Netscape Bookmark HTML",
        shortcut: None,
    },
    ShellCommandDef {
        id: "shortcuts.guide",
        title: "Keyboard shortcuts",
        subtitle: "Show keyboard shortcuts and per-site Ctrl+K passthrough",
        shortcut: Some("Ctrl+?"),
    },
    ShellCommandDef {
        id: "settings.open",
        title: "Settings & Control Centre",
        subtitle: "Configure browsing, appearance, reader, shield, vault, RAM, sync, and config.lua",
        shortcut: Some("Ctrl+,"),
    },
    ShellCommandDef {
        id: "config.reload",
        title: "Reload configuration",
        subtitle: "Reload config.lua settings",
        shortcut: None,
    },
    ShellCommandDef {
        id: "workspace.change_icon",
        title: "Change workspace icon",
        subtitle: "Pick a custom icon for the current workspace",
        shortcut: None,
    },
    ShellCommandDef {
        id: "folder.new_tab",
        title: "New tab folder",
        subtitle: "Create a collapsible folder in the tab bar",
        shortcut: None,
    },
    ShellCommandDef {
        id: "folder.new_pinned",
        title: "New pinned folder",
        subtitle: "Create a persistent pinned folder at the top of the tab bar",
        shortcut: None,
    },
    ShellCommandDef {
        id: "folder.group_active_tab",
        title: "Group current tab in new folder",
        subtitle: "Create a tab folder and move the active tab into it",
        shortcut: None,
    },
    ShellCommandDef {
        id: "workspace.private",
        title: "Open Private workspace",
        subtitle: "Switch to an ephemeral incognito workspace (not saved)",
        shortcut: Some("Ctrl+Shift+N"),
    },
    ShellCommandDef {
        id: "workspace.end_private",
        title: "End Private session",
        subtitle: "Close all private tabs and purge ephemeral cookies/storage",
        shortcut: None,
    },
    ShellCommandDef {
        id: "split.close",
        title: "Close split view",
        subtitle: "Return to a single pane keeping both tabs open",
        shortcut: None,
    },
    ShellCommandDef {
        id: "split.swap",
        title: "Swap split panes",
        subtitle: "Swap primary and secondary panes in split view",
        shortcut: None,
    },
    ShellCommandDef {
        id: "split.flip",
        title: "Flip split layout",
        subtitle: "Toggle split view between side-by-side and stacked",
        shortcut: None,
    },
    ShellCommandDef {
        id: "devtools.toggle",
        title: "Inspect / Toggle DevTools",
        subtitle: "Open or close docked Chromium DevTools (Elements, Console, Network)",
        shortcut: Some("F12"),
    },
    ShellCommandDef {
        id: "devtools.picker",
        title: "Inspect element on page",
        subtitle: "Hover and click any DOM node to inspect it in DevTools",
        shortcut: None,
    },
    ShellCommandDef {
        id: "page.find",
        title: "Find in page",
        subtitle: "Search text on the active web page or Reader Mode article",
        shortcut: Some("Ctrl+F"),
    },
    ShellCommandDef {
        id: "page.view_source",
        title: "View page source",
        subtitle: "Open syntax-highlighted HTML source in a new tab",
        shortcut: Some("Ctrl+U"),
    },
    ShellCommandDef {
        id: "page.print_pdf",
        title: "Print / Save page as PDF",
        subtitle: "Export the current page as a tagged PDF into ~/Downloads",
        shortcut: Some("Ctrl+P"),
    },
    ShellCommandDef {
        id: "window.new",
        title: "New browser window",
        subtitle: "Open a new independent Omasium window (app_id = omasium)",
        shortcut: Some("Ctrl+N"),
    },
    ShellCommandDef {
        id: "tab.undo_move",
        title: "Undo tab move",
        subtitle: "Return the last moved tab to its window and position",
        shortcut: None,
    },
    ShellCommandDef {
        id: "tab.detach",
        title: "Detach tab to new window",
        subtitle: "Move the active tab into its own Omasium window",
        shortcut: None,
    },
    ShellCommandDef {
        id: "peek.open",
        title: "Open in Little Omasium Peek",
        subtitle: "Open active page in ephemeral floating Peek popup (Ctrl+O promotes to Main)",
        shortcut: Some("Ctrl+Alt+O"),
    },
    ShellCommandDef {
        id: "pip.toggle",
        title: "Toggle Picture-in-Picture",
        subtitle: "Open compact floating Picture-in-Picture window (app_id = omasium-pip)",
        shortcut: Some("Ctrl+Alt+P"),
    },
    ShellCommandDef {
        id: "route.always_here",
        title: "Always open this site in current workspace",
        subtitle: "Save a 1-click xdg-open site routing rule in ~/.config/omasium/routing.toml",
        shortcut: None,
    },
    ShellCommandDef {
        id: "window.quit_all",
        title: "Quit and keep all windows",
        subtitle: "Save ordinary windows and tabs for the next launch",
        shortcut: None,
    },
    ShellCommandDef {
        id: "updates.check",
        title: "Check for updates",
        subtitle: "Compare this version with the latest stable Omasium release on GitHub",
        shortcut: None,
    },
    ShellCommandDef {
        id: "updates.open",
        title: "Open Omasium releases",
        subtitle: "View release notes and installation options on GitHub",
        shortcut: None,
    },
    ShellCommandDef {
        id: "passkey.check_phone",
        title: "Check phone passkeys",
        subtitle: "Check Bluetooth before using an iPhone or Android passkey",
        shortcut: None,
    },
];

fn humanize_action_id(id: &str) -> String {
    match id {
        "tab.back" => return "Go back".to_owned(),
        "tab.forward" => return "Go forward".to_owned(),
        "tab.reopen" => return "Reopen closed tab".to_owned(),
        "tab.duplicate" => return "Duplicate tab".to_owned(),
        "tab.detach" => return "Detach tab to window".to_owned(),
        "tab.mute" => return "Mute or unmute tab".to_owned(),
        "panel.restore" => return "Restore right panel".to_owned(),
        "window.new" => return "New window".to_owned(),
        "window.new_private" => return "New private window".to_owned(),
        "window.fullscreen" => return "Toggle fullscreen".to_owned(),
        "pin.reset" => return "Reset pin to home URL".to_owned(),
        _ => {}
    }
    let words: Vec<String> = id
        .split(['.', '_', ':'])
        .filter(|part| !part.is_empty())
        .enumerate()
        .map(|(idx, part)| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) if idx == 0 => {
                    let mut s = first.to_uppercase().to_string();
                    s.push_str(&chars.as_str().to_ascii_lowercase());
                    s
                }
                _ => part.to_ascii_lowercase(),
            }
        })
        .collect();
    if words.is_empty() {
        id.to_owned()
    } else {
        words.join(" ")
    }
}

fn format_shortcut_spaced(shortcut: &str) -> String {
    shortcut
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| match part {
            "Shift" | "shift" => "⇧",
            other => other,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn build_dynamic_workspace_commands(query: &str, sources: &PaletteSources) -> Vec<PaletteItem> {
    let mut items = Vec::new();
    if !sources.is_private_workspace {
        for (idx, ws_name) in &sources.other_workspaces {
            let title = format!("Move tab to {ws_name}");
            let sub = format!("Transfer active tab to workspace {ws_name} without reloading");
            if let Some(m) = score_match(query, &title, &sub) {
                items.push(PaletteItem {
                    kind: PaletteItemKind::Command,
                    title,
                    subtitle: sub,
                    enter_label: PaletteItemKind::Command.enter_label(),
                    shortcut: None,
                    action: PaletteAction::MoveActiveTabToWorkspace(*idx),
                    score: 520 + m,
                });
            }
        }
    }
    items
}

fn build_command_items(query: &str, sources: &PaletteSources) -> Vec<PaletteItem> {
    let mut items = Vec::new();
    let mut seen_ids = std::collections::BTreeSet::new();

    for cmd in SHELL_COMMANDS {
        if cmd.id == "workspace.end_private" && !sources.is_private_workspace {
            continue;
        }
        if matches!(cmd.id, "split.close" | "split.swap" | "split.flip") && !sources.is_split_active
        {
            continue;
        }
        seen_ids.insert(cmd.id.to_owned());
        if let Some(m) = score_match(query, cmd.title, &format!("{} {}", cmd.id, cmd.subtitle)) {
            items.push(PaletteItem {
                kind: PaletteItemKind::Command,
                title: cmd.title.to_owned(),
                subtitle: cmd.subtitle.to_owned(),
                enter_label: PaletteItemKind::Command.enter_label(),
                shortcut: cmd.shortcut.map(str::to_owned),
                action: PaletteAction::RunCommand(cmd.id.to_owned()),
                score: 500 + m,
            });
        }
    }

    items.extend(build_dynamic_workspace_commands(query, sources));

    // User-defined Lua commands (`config.commands`).
    for (id, title) in &sources.user_commands {
        if !seen_ids.insert(id.clone()) {
            continue;
        }
        if let Some(m) = score_match(query, title, id) {
            items.push(PaletteItem {
                kind: PaletteItemKind::Command,
                title: title.clone(),
                subtitle: "User command".to_owned(),
                enter_label: PaletteItemKind::Command.enter_label(),
                shortcut: None,
                action: PaletteAction::RunCommand(id.clone()),
                score: 480 + m,
            });
        }
    }

    // Remaining actions from the unified `omasium-protocol::ActionCatalog`.
    for spec in ActionCatalog::standard().list() {
        let id = spec.id.as_str();
        if seen_ids.contains(id) {
            continue;
        }
        let title = humanize_action_id(id);
        if let Some(m) = score_match(query, &title, &format!("{id} {}", spec.summary)) {
            items.push(PaletteItem {
                kind: PaletteItemKind::Command,
                title,
                subtitle: spec.summary.clone(),
                enter_label: PaletteItemKind::Command.enter_label(),
                shortcut: spec.default_shortcut.clone(),
                action: PaletteAction::RunCommand(id.to_owned()),
                score: 300 + m,
            });
        }
    }

    items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.title.cmp(&b.title)));
    items.truncate(MAX_PALETTE_RESULTS);
    items
}

fn build_agent_items(query: &str, sources: &PaletteSources) -> Vec<PaletteItem> {
    let mut items = Vec::new();

    let default_label = match sources.default_agent_name.as_deref() {
        Some(name) if !name.trim().is_empty() => format!("Omarchy Agent ({name})"),
        _ => "Omarchy Agent".to_owned(),
    };
    let default_sub = match sources.default_agent_name.as_deref() {
        Some(_) => "Scoped to current page, workspace, and project".to_owned(),
        None => "Choose a default coding agent in the Agent tab".to_owned(),
    };
    if let Some(m) = score_match(query, &default_label, &default_sub) {
        items.push(PaletteItem {
            kind: PaletteItemKind::Agent,
            title: default_label,
            subtitle: default_sub,
            enter_label: "Open Agent ↵",
            shortcut: Some("Ctrl+Alt+A".to_owned()),
            action: PaletteAction::OpenAgentTab,
            score: 900 + m,
        });
    }

    // Only list external CLI sessions when actually connected (`docs/plan.md`).
    for session in &sources.connected_agents {
        if let Some(m) = score_match(query, &session.label, &session.origin) {
            let action = match session.tab_id {
                Some(tid) => PaletteAction::ActivateTab(tid),
                None => PaletteAction::OpenAgentTab,
            };
            items.push(PaletteItem {
                kind: PaletteItemKind::Agent,
                title: format!("@{}", session.label),
                subtitle: format!("Connected session · {}", session.origin),
                enter_label: "Focus agent tab ↵",
                shortcut: None,
                action,
                score: 850 + m,
            });
        }
    }

    items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.title.cmp(&b.title)));
    items.truncate(MAX_PALETTE_RESULTS);
    items
}

/// Build the deterministically ranked palette rows for `raw_query`.
///
/// - `>` prefix -> Commands only (`ActionCatalog` + shell commands + Lua commands).
/// - `@` prefix -> Agents only (embedded Omarchy default agent + connected CLI sessions).
/// - Empty query -> 4 local fixture pages (`Journal`, `Draft`, `Geometry`, `Controls`)
///   at indices `0..4` (preserving `scripts/input-smoke`), followed by open tabs and
///   high-frequency commands.
/// - Non-empty mixed query -> Literal URL or explicitly labelled Web Search FIRST,
///   then ranked open tabs, pins, Saved bookmarks, Reading list, Notes, Visited history,
///   and matching commands.
#[must_use]
pub fn build_palette_results(raw_query: &str, sources: &PaletteSources) -> Vec<PaletteItem> {
    let (mode, query) = parse_palette_query(raw_query);

    match mode {
        PaletteMode::Commands => return build_command_items(query, sources),
        PaletteMode::Agents => return build_agent_items(query, sources),
        PaletteMode::Mixed => {}
    }

    if query.is_empty() {
        let mut items = Vec::new();
        // Rows 0..4 MUST remain the 4 local fixture routes in exact order for `scripts/input-smoke`!
        for (idx, (label, route)) in palette_local_pages().into_iter().enumerate() {
            items.push(PaletteItem {
                kind: PaletteItemKind::LocalFixture,
                title: label.to_owned(),
                subtitle: route.url().to_owned(),
                enter_label: PaletteItemKind::LocalFixture.enter_label(),
                shortcut: None,
                action: PaletteAction::Navigate(Page::Web(route)),
                score: 10_000 - (idx as i32),
            });
        }
        // Open tabs (excluding active tab to reduce noise when 1 tab is open).
        for tab in &sources.open_tabs {
            if !tab.is_active {
                items.push(PaletteItem {
                    kind: PaletteItemKind::OpenTab,
                    title: tab.title.clone(),
                    subtitle: tab.host.clone(),
                    enter_label: PaletteItemKind::OpenTab.enter_label(),
                    shortcut: None,
                    action: PaletteAction::ActivateTab(tab.id),
                    score: 5000,
                });
            }
        }
        // Quick everyday commands when palette is opened blank.
        for cmd in SHELL_COMMANDS.iter().take(6) {
            items.push(PaletteItem {
                kind: PaletteItemKind::Command,
                title: cmd.title.to_owned(),
                subtitle: cmd.subtitle.to_owned(),
                enter_label: PaletteItemKind::Command.enter_label(),
                shortcut: cmd.shortcut.map(str::to_owned),
                action: PaletteAction::RunCommand(cmd.id.to_owned()),
                score: 2000,
            });
        }
        items.truncate(MAX_PALETTE_RESULTS);
        return items;
    }

    let mut ranked = Vec::new();

    // 1. Primary action FIRST: literal URL navigation vs explicitly labelled web search (`docs/plan.md`).
    let primary_row = if let Some(page) = classify_literal_url(query) {
        let addr = page.address().to_owned();
        PaletteItem {
            kind: PaletteItemKind::NavigateUrl,
            title: addr,
            subtitle: String::new(),
            enter_label: PaletteItemKind::NavigateUrl.enter_label(),
            shortcut: None,
            action: PaletteAction::Navigate(page),
            score: 100_000,
        }
    } else {
        let search_page = build_web_search_page(query, &sources.search_url_template);
        let engine_host = classify_origin(search_page.address()).host;
        PaletteItem {
            kind: PaletteItemKind::WebSearch,
            title: format!("Search web for \"{query}\""),
            subtitle: engine_host,
            enter_label: PaletteItemKind::WebSearch.enter_label(),
            shortcut: None,
            action: PaletteAction::Navigate(search_page),
            score: 100_000,
        }
    };

    // 2. Open tabs.
    for tab in &sources.open_tabs {
        if let Some(m) = score_match(query, &tab.title, &tab.url) {
            ranked.push(PaletteItem {
                kind: PaletteItemKind::OpenTab,
                title: tab.title.clone(),
                subtitle: if tab.is_active {
                    format!("{} · Current tab", tab.host)
                } else {
                    tab.host.clone()
                },
                enter_label: PaletteItemKind::OpenTab.enter_label(),
                shortcut: None,
                action: PaletteAction::ActivateTab(tab.id),
                score: 9_000 + m,
            });
        }
    }

    // 3. Persistent Pins.
    for pin in &sources.pins {
        if let Some(m) = score_match(query, &pin.title, &pin.url) {
            ranked.push(PaletteItem {
                kind: PaletteItemKind::Pin,
                title: pin.title.clone(),
                subtitle: pin.url.clone(),
                enter_label: PaletteItemKind::Pin.enter_label(),
                shortcut: None,
                action: PaletteAction::ActivatePin(pin.id),
                score: 8_500 + m,
            });
        }
    }

    // 4. Local compiled fixture pages.
    for (label, route) in palette_local_pages() {
        if let Some(m) = score_match(query, label, route.url()) {
            ranked.push(PaletteItem {
                kind: PaletteItemKind::LocalFixture,
                title: label.to_owned(),
                subtitle: route.url().to_owned(),
                enter_label: PaletteItemKind::LocalFixture.enter_label(),
                shortcut: None,
                action: PaletteAction::Navigate(Page::Web(route)),
                score: 8_000 + m,
            });
        }
    }

    // 5. Saved bookmarks.
    for bm in &sources.bookmarks {
        let secondary = if bm.path_tags.is_empty() {
            bm.canonical_url.clone()
        } else {
            format!("{} · {}", bm.path_tags, bm.canonical_url)
        };
        if let Some(m) = score_match(query, &bm.title, &secondary) {
            ranked.push(PaletteItem {
                kind: PaletteItemKind::Bookmark,
                title: bm.title.clone(),
                subtitle: secondary,
                enter_label: PaletteItemKind::Bookmark.enter_label(),
                shortcut: None,
                action: PaletteAction::Navigate(Page::from_stored_url(&bm.url)),
                score: 7_500 + m,
            });
        }
    }

    // 6. Reading list.
    for item in &sources.reading_items {
        let tags = item.tags.join(" ");
        let secondary = format!("{} · {} words · {}", item.site, item.word_count, tags);
        if let Some(m) = score_match(query, &item.title, &secondary)
            .or_else(|| sources.reading_matches.contains(&item.id).then_some(1))
        {
            ranked.push(PaletteItem {
                kind: PaletteItemKind::ReadingItem,
                title: item.title.clone(),
                subtitle: format!("{} · {} words", item.site, item.word_count),
                enter_label: PaletteItemKind::ReadingItem.enter_label(),
                shortcut: None,
                action: PaletteAction::OpenReadingItem {
                    id: item.id,
                    url: item.url.clone(),
                    title: item.title.clone(),
                    file_path: item.file_path.clone(),
                },
                score: 7_000 + m,
            });
        }
    }

    // 7. Owner-only Notes (deduplicated by path).
    let mut seen_note_paths = std::collections::BTreeSet::new();
    for note in &sources.notes_meta {
        seen_note_paths.insert(note.file_path.clone());
        let sub = note
            .canonical_url
            .clone()
            .unwrap_or_else(|| note.file_path.clone());
        if let Some(m) = score_match(query, &note.title, &sub)
            .or_else(|| sources.note_matches.contains(&note.id).then_some(1))
        {
            ranked.push(PaletteItem {
                kind: PaletteItemKind::Note,
                title: note.title.clone(),
                subtitle: sub,
                enter_label: PaletteItemKind::Note.enter_label(),
                shortcut: None,
                action: PaletteAction::OpenNote {
                    file_path: note.file_path.clone(),
                    canonical_url: note.canonical_url.clone(),
                    is_workspace: note.scope_kind == omasium_store::NoteScopeKind::Workspace,
                },
                score: 6_500 + m,
            });
        }
    }
    for (title, path, is_ws) in &sources.disk_notes {
        if !seen_note_paths.insert(path.clone()) {
            continue;
        }
        if let Some(m) = score_match(query, title, path) {
            ranked.push(PaletteItem {
                kind: PaletteItemKind::Note,
                title: title.clone(),
                subtitle: path.clone(),
                enter_label: PaletteItemKind::Note.enter_label(),
                shortcut: None,
                action: PaletteAction::OpenNote {
                    file_path: path.clone(),
                    canonical_url: None,
                    is_workspace: *is_ws,
                },
                score: 6_400 + m,
            });
        }
    }

    // 8. Visited history.
    for (url, title, host) in &sources.recent_visits {
        let label = tab_display_label(title, url);
        if let Some(m) = score_match(query, &label, url)
            .or_else(|| sources.visited_matches.contains(url).then_some(1))
        {
            ranked.push(PaletteItem {
                kind: PaletteItemKind::Visited,
                title: label,
                subtitle: if host.is_empty() {
                    url.clone()
                } else {
                    format!("{host} · {url}")
                },
                enter_label: PaletteItemKind::Visited.enter_label(),
                shortcut: None,
                action: PaletteAction::Navigate(Page::from_stored_url(url)),
                score: 6_000 + m,
            });
        }
    }

    // 9. Matching shell & protocol commands.
    for cmd in SHELL_COMMANDS {
        if cmd.id == "workspace.end_private" && !sources.is_private_workspace {
            continue;
        }
        if matches!(cmd.id, "split.close" | "split.swap" | "split.flip") && !sources.is_split_active
        {
            continue;
        }
        if let Some(m) = score_match(query, cmd.title, &format!("{} {}", cmd.id, cmd.subtitle)) {
            ranked.push(PaletteItem {
                kind: PaletteItemKind::Command,
                title: cmd.title.to_owned(),
                subtitle: cmd.subtitle.to_owned(),
                enter_label: PaletteItemKind::Command.enter_label(),
                shortcut: cmd.shortcut.map(str::to_owned),
                action: PaletteAction::RunCommand(cmd.id.to_owned()),
                score: 5_000 + m,
            });
        }
    }
    for mut item in build_dynamic_workspace_commands(query, sources) {
        item.score += 4_500;
        ranked.push(item);
    }

    ranked.sort_by(|a, b| {
        let section_rank = |k: PaletteItemKind| -> u8 {
            match k {
                PaletteItemKind::OpenTab
                | PaletteItemKind::Pin
                | PaletteItemKind::Bookmark
                | PaletteItemKind::ReadingItem
                | PaletteItemKind::Note
                | PaletteItemKind::Visited => 0,
                PaletteItemKind::LocalFixture => 1,
                PaletteItemKind::Command => 2,
                PaletteItemKind::Agent => 3,
                PaletteItemKind::NavigateUrl | PaletteItemKind::WebSearch => 0,
            }
        };
        section_rank(a.kind)
            .cmp(&section_rank(b.kind))
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| a.title.cmp(&b.title))
    });
    let mut out = Vec::with_capacity(MAX_PALETTE_RESULTS);
    out.push(primary_row);
    out.extend(ranked.into_iter().take(MAX_PALETTE_RESULTS - 1));
    out
}

thread_local! {
    static PALETTE_PLACEHOLDER_STATE: Cell<Option<(gpui::EntityId, bool)>> = const { Cell::new(None) };
}

#[derive(IntoElement)]
struct PaletteSearchInput {
    state: Entity<InputState>,
    placeholder: SharedString,
    new_tab_mode: bool,
}

impl RenderOnce for PaletteSearchInput {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = (self.state.entity_id(), self.new_tab_mode);
        let needs_sync = PALETTE_PLACEHOLDER_STATE.with(|cell| {
            if cell.get() == Some(key) {
                false
            } else {
                cell.set(Some(key));
                true
            }
        });
        if needs_sync {
            self.state.update(cx, |state, cx| {
                state.set_placeholder(self.placeholder, window, cx);
            });
        }
        SearchInput::new(&self.state)
    }
}

fn palette_keycap(label: &'static str, theme: &Theme) -> impl IntoElement + use<> {
    div()
        .px(px(5.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .font_family(theme.font_mono.clone())
        .text_size(px(theme.text_meta()))
        .text_color(rgb(theme.secondary))
        .child(label)
}

/// Render the `Ctrl+K` / `Ctrl+T` / `Ctrl+Shift+P` mixed search & command palette modal card.
#[allow(clippy::too_many_arguments, dead_code)]
pub fn render_palette_card(
    shell: &Shell,
    query: &str,
    items: &[PaletteItem],
    selected_idx: usize,
    new_tab_mode: bool,
    input_entity: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let ephemeral_scroll = ScrollHandle::new();
    let ephemeral_last = Cell::new(None);
    render_palette_card_with_scroll(
        shell,
        query,
        items,
        selected_idx,
        new_tab_mode,
        input_entity,
        &ephemeral_scroll,
        &ephemeral_last,
        theme,
        cx,
    )
}

fn palette_item_url<'a>(item: &'a PaletteItem, shell: &'a Shell) -> Option<String> {
    match &item.action {
        PaletteAction::Navigate(page) => Some(page.address().to_owned()),
        PaletteAction::ActivateTab(tid) => shell.controller_tab_url(*tid),
        PaletteAction::ActivatePin(pid) => shell.controller_pin_url(*pid),
        PaletteAction::OpenReadingItem { url, .. } => Some(url.clone()),
        PaletteAction::OpenNote { canonical_url, .. } => canonical_url.clone(),
        PaletteAction::RunCommand(_)
        | PaletteAction::OpenAgentTab
        | PaletteAction::MoveActiveTabToWorkspace(_) => None,
    }
}

fn render_palette_lead(
    shell: &Shell,
    item: &PaletteItem,
    is_selected: bool,
    theme: &Theme,
) -> AnyElement {
    let color = if is_selected {
        theme.accent
    } else {
        theme.muted
    };
    if let Some(url) = palette_item_url(item, shell)
        && matches!(
            item.kind,
            PaletteItemKind::OpenTab
                | PaletteItemKind::Pin
                | PaletteItemKind::Bookmark
                | PaletteItemKind::Visited
                | PaletteItemKind::ReadingItem
        )
        && let Some(favicon) = shell.favicon_for_url(&url)
    {
        return render_site_favicon(Some(&favicon), &url, 16., color, false);
    }
    match item.kind {
        PaletteItemKind::Command => div()
            .font_family(theme.font_mono.clone())
            .text_size(px(12.))
            .text_color(rgb(color))
            .child(">")
            .into_any_element(),
        PaletteItemKind::Agent => div()
            .font_family(theme.font_mono.clone())
            .text_size(px(12.))
            .text_color(rgb(color))
            .child("@")
            .into_any_element(),
        PaletteItemKind::NavigateUrl => icon_svg(Icon::ExternalLink, 14., color).into_any_element(),
        PaletteItemKind::WebSearch => icon_svg(Icon::Search, 14., color).into_any_element(),
        PaletteItemKind::LocalFixture => {
            icon_svg(Icon::InternalPage, 14., color).into_any_element()
        }
        PaletteItemKind::OpenTab => icon_svg(Icon::Globe, 14., color).into_any_element(),
        PaletteItemKind::Pin => icon_svg(Icon::Pin, 14., color).into_any_element(),
        PaletteItemKind::Bookmark => icon_svg(Icon::Bookmark, 14., color).into_any_element(),
        PaletteItemKind::ReadingItem => icon_svg(Icon::Reader, 14., color).into_any_element(),
        PaletteItemKind::Note => icon_svg(Icon::Note, 14., color).into_any_element(),
        PaletteItemKind::Visited => icon_svg(Icon::History, 14., color).into_any_element(),
    }
}

/// Stateful-scroll palette card renderer used by [`super::views::render_overlay`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_palette_card_with_scroll(
    shell: &Shell,
    query: &str,
    items: &[PaletteItem],
    selected_idx: usize,
    new_tab_mode: bool,
    input_entity: &Entity<InputState>,
    scroll_handle: &ScrollHandle,
    last_scrolled: &Cell<Option<(usize, usize)>>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let (mode, _) = parse_palette_query(query);
    let dismiss_entity = cx.entity().downgrade();
    let active_idx = if items.is_empty() {
        0
    } else {
        selected_idx.min(items.len() - 1)
    };
    let rows: Vec<PaletteItem> = items.to_vec();
    let total_rows = rows.len();

    let mut list_children: Vec<AnyElement> = Vec::with_capacity(total_rows + 4);
    let mut prev_section: Option<&'static str> = None;
    let mut active_child_ix: Option<usize> = None;

    if rows.is_empty() {
        list_children.push(
            div()
                .px(px(12.))
                .py(px(20.))
                .text_size(px(theme.text_ui()))
                .text_color(rgb(theme.muted))
                .child("No matches here.")
                .into_any_element(),
        );
    } else {
        for (idx, item) in rows.into_iter().enumerate() {
            let section = item.kind.section_title();
            if let Some(sec_label) = section
                && prev_section != Some(sec_label)
            {
                let is_first = list_children.is_empty();
                list_children.push(
                    div()
                        .flex_none()
                        .mt(px(if is_first { 2. } else { 8. }))
                        .mb(px(2.))
                        .px(px(12.))
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(sec_label)
                        .into_any_element(),
                );
                prev_section = Some(sec_label);
            }

            let is_selected = idx == active_idx;
            if is_selected {
                // When returning to index 0, reveal its leading section header if present.
                active_child_ix = Some(if idx == 0 { 0 } else { list_children.len() });
            }

            let lead_el = render_palette_lead(shell, &item, is_selected, theme);
            let action = item.action.clone();
            let title = item.title;
            let subtitle = item.subtitle;
            let cmd_id_suffix: Option<String> = if mode == PaletteMode::Commands {
                match &item.action {
                    PaletteAction::RunCommand(id) => Some(id.clone()),
                    _ => None,
                }
            } else {
                None
            };
            let verb = match (&item.kind, &item.action) {
                (PaletteItemKind::Agent, PaletteAction::ActivateTab(_)) => "Focus",
                (PaletteItemKind::WebSearch, _) if new_tab_mode => "Search tab",
                (
                    PaletteItemKind::NavigateUrl
                    | PaletteItemKind::LocalFixture
                    | PaletteItemKind::Bookmark
                    | PaletteItemKind::Visited
                    | PaletteItemKind::ReadingItem,
                    _,
                ) if new_tab_mode => "New tab",
                (kind, _) => kind.short_verb(),
            };
            let action_text = match item.shortcut.as_deref() {
                Some(sc) => {
                    let pretty = format_shortcut_spaced(sc);
                    if is_selected {
                        format!("{verb} · {pretty} ↵")
                    } else {
                        format!("{verb} · {pretty}")
                    }
                }
                None => {
                    if is_selected {
                        format!("{verb} ↵")
                    } else {
                        verb.to_owned()
                    }
                }
            };
            let has_secondary = !subtitle.is_empty() || cmd_id_suffix.is_some();
            let hover_bg = theme.hover_fill();

            list_children.push(
                div()
                    .id(("palette-row", idx))
                    .role(Role::Button)
                    .aria_label(title.clone())
                    .cursor_pointer()
                    .flex_none()
                    .relative()
                    .overflow_hidden()
                    .h(px(34.))
                    .px(px(12.))
                    .rounded(px(4.))
                    .bg(rgb(if is_selected {
                        theme.wash
                    } else {
                        theme.background
                    }))
                    .when(!is_selected, |el| el.hover(move |s| s.bg(rgb(hover_bg))))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .when(is_selected, |el| {
                        el.child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(3.))
                                .bg(rgb(theme.accent)),
                        )
                    })
                    .on_any_mouse_down(cx.listener(
                        move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            if event.button != MouseButton::Left {
                                return;
                            }
                            this.execute_palette_action(
                                action.clone(),
                                Some(pointer_button(event.button)),
                                window,
                                cx,
                            );
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(16.))
                                    .h(px(16.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(lead_el),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(10.))
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .when(has_secondary, |el| {
                                                el.flex_none().max_w(px(300.))
                                            })
                                            .when(!has_secondary, |el| el.flex_1().min_w_0())
                                            .truncate()
                                            .text_size(px(theme.text_ui().max(13.)))
                                            .text_color(rgb(theme.foreground))
                                            .child(title),
                                    )
                                    .when(!subtitle.is_empty(), |row| {
                                        row.child(
                                            div()
                                                .when(cmd_id_suffix.is_none(), |el| {
                                                    el.flex_1().min_w_0()
                                                })
                                                .when(cmd_id_suffix.is_some(), |el| {
                                                    el.min_w_0().flex_shrink(1.0)
                                                })
                                                .truncate()
                                                .text_size(px(theme.text_meta()))
                                                .text_color(rgb(theme.muted))
                                                .child(subtitle),
                                        )
                                    })
                                    .when_some(cmd_id_suffix, |row, cmd_id| {
                                        row.child(
                                            div()
                                                .flex_none()
                                                .font_family(theme.font_mono.clone())
                                                .text_size(px(theme.text_meta()))
                                                .text_color(rgb(theme.muted))
                                                .child(cmd_id),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_family(theme.font_mono.clone())
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(if is_selected {
                                theme.accent
                            } else {
                                theme.muted
                            }))
                            .child(action_text),
                    )
                    .into_any_element(),
            );
        }
    }

    if let Some(child_ix) = active_child_ix {
        let key = (active_idx, total_rows);
        if last_scrolled.get() != Some(key) {
            scroll_handle.scroll_to_item(child_ix);
            last_scrolled.set(Some(key));
        }
    }

    div()
        .id("browser-overlay-card")
        .role(Role::Dialog)
        .aria_label("Command palette")
        .a11y_synthetic_children(|builder| {
            builder.parent_node().set_modal();
        })
        .w(px(670.))
        .max_w_full()
        .rounded(px(8.))
        .overflow_hidden()
        .flex()
        .flex_col()
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
        // Capture Up/Down/Tab/Escape BEFORE the focused search InputState swallows them.
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            let ks = &event.keystroke;
            if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
                return;
            }
            match ks.key.as_str() {
                "up" => {
                    this.step_palette_selection(true, cx);
                    cx.stop_propagation();
                }
                "down" => {
                    this.step_palette_selection(false, cx);
                    cx.stop_propagation();
                }
                "tab" => {
                    this.step_palette_selection(ks.modifiers.shift, cx);
                    cx.stop_propagation();
                }
                "escape" => {
                    this.dismiss_overlay(None, window, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
        }))
        // Input IS the header: clean borderless search input + quiet Esc keycap + hairline underneath.
        .child(
            div()
                .w_full()
                .px(px(16.))
                .py(px(12.))
                .border_b_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .flex_none()
                        .w(px(18.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon_svg(
                            if new_tab_mode {
                                Icon::Plus
                            } else {
                                Icon::Search
                            },
                            16.,
                            theme.accent,
                        )),
                )
                .when(new_tab_mode, |hdr| {
                    hdr.child(
                        div()
                            .flex_none()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(rgb(theme.wash))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .font_family(theme.font_mono.clone())
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.accent))
                            .child("New tab"),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(theme.size + 3.))
                        .text_color(rgb(theme.foreground))
                        .child(PaletteSearchInput {
                            state: input_entity.clone(),
                            placeholder: if new_tab_mode {
                                "Open a new tab, search, or browse history...".into()
                            } else {
                                "Search or enter an address".into()
                            },
                            new_tab_mode,
                        }),
                )
                .child(
                    div()
                        .id("overlay-dismiss")
                        .role(Role::Button)
                        .aria_label("Dismiss overlay")
                        .cursor_pointer()
                        .flex_none()
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .font_family(theme.font_mono.clone())
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .hover(|s| s.text_color(rgb(theme.foreground)))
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
                        .child("Esc"),
                ),
        )
        .child(
            div()
                .id("palette-results")
                .max_h(px(396.))
                .overflow_y_scroll()
                .track_scroll(scroll_handle)
                .p(px(6.))
                .flex()
                .flex_col()
                .gap(px(0.))
                .children(list_children),
        )
        .child(
            div()
                .px(px(16.))
                .py(px(9.))
                .bg(rgb(theme.field))
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(14.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(palette_keycap("↑ ↓", theme))
                                .child("Move"),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(palette_keycap("↵", theme))
                                .child("Choose"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(14.))
                        .child(
                            div()
                                .id("palette-hint-commands")
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .hover(|s| s.text_color(rgb(theme.foreground)))
                                .on_any_mouse_down(cx.listener(
                                    |this, event: &MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        if event.button == MouseButton::Left {
                                            this.set_palette_query("> ".to_owned(), window, cx);
                                        }
                                    },
                                ))
                                .child(palette_keycap(">", theme))
                                .child("Commands"),
                        )
                        .child(
                            div()
                                .id("palette-hint-agents")
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .hover(|s| s.text_color(rgb(theme.foreground)))
                                .on_any_mouse_down(cx.listener(
                                    |this, event: &MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        if event.button == MouseButton::Left {
                                            this.set_palette_query("@".to_owned(), window, cx);
                                        }
                                    },
                                ))
                                .child(palette_keycap("@", theme))
                                .child("Agents"),
                        ),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_core::{ProfileId, UlidGenerator};
    use omasium_store::{HlcTimestamp, NoteScopeKind, ReadingStatus};

    fn sample_sources() -> PaletteSources {
        let mut ulids = UlidGenerator::default();
        let pid = ProfileId::from_ulid(ulids.generate(1_700_000_000_000));
        let hlc = HlcTimestamp::new(1_700_000_000_000, 0, "local").unwrap();
        PaletteSources {
            reading_matches: Default::default(),
            note_matches: Default::default(),
            visited_matches: Default::default(),
            open_tabs: vec![
                PaletteTabInput {
                    id: TabId::from_ulid(ulids.generate(1_700_000_000_001)),
                    title: "Hyprland Hotplug PR #482".into(),
                    url: "https://github.com/omarchy/shell/pull/482".into(),
                    host: "github.com".into(),
                    is_active: false,
                },
                PaletteTabInput {
                    id: TabId::from_ulid(ulids.generate(1_700_000_000_002)),
                    title: "Draft".into(),
                    url: "omasium://draft/".into(),
                    host: "draft".into(),
                    is_active: true,
                },
            ],
            pins: vec![PalettePinInput {
                id: PinId::from_ulid(ulids.generate(1_700_000_000_003)),
                title: "Rust GPUI Docs".into(),
                url: "https://docs.rs/gpui".into(),
            }],
            bookmarks: vec![BookmarkRecord {
                id: ulids.generate(1_700_000_000_004),
                profile_id: pid,
                url: "https://wayland.freedesktop.org/dmabuf".into(),
                canonical_url: "https://wayland.freedesktop.org/dmabuf".into(),
                title: "Wayland DMA-BUF Notes".into(),
                path_tags: "dev/wayland".into(),
                sort_key: "0001".into(),
                created_at_ms: 1_700_000_000_004,
                hlc_ts: hlc.clone(),
                deleted_at: None,
            }],
            reading_items: vec![ReadingItemRecord {
                id: ulids.generate(1_700_000_000_005),
                url: "https://lwn.net/Articles/dmabuf".into(),
                canonical_url: "https://lwn.net/Articles/dmabuf".into(),
                title: "Zero-Copy DMA-BUF Composition".into(),
                site: "lwn.net".into(),
                author: None,
                file_path: "/tmp/zero-copy.md".into(),
                content_sha256: "abc".into(),
                status: ReadingStatus::Unread,
                scroll_pct: 0.0,
                word_count: 1240,
                tags: vec!["wayland".into(), "graphics".into()],
                saved_at_ms: 1_700_000_000_005,
                hlc_ts: hlc.clone(),
                deleted_at: None,
            }],
            notes_meta: vec![NoteMetaRecord {
                id: ulids.generate(1_700_000_000_006),
                scope_kind: NoteScopeKind::Page,
                canonical_url: Some("https://github.com/omarchy/shell/pull/482".into()),
                pin_id: None,
                workspace_id: None,
                file_path: "/tmp/note-482.md".into(),
                title: "EDID serial fallback checklist".into(),
                content_sha256: "def".into(),
                updated_at_ms: 1_700_000_000_006,
                hlc_ts: hlc,
                deleted_at: None,
            }],
            disk_notes: Vec::new(),
            recent_visits: vec![(
                "https://doc.qt.io/qt-6/qguiapplication.html".into(),
                "QGuiApplication Class".into(),
                "doc.qt.io".into(),
            )],
            search_url_template: "https://duckduckgo.com/?q={query}".into(),
            default_agent_name: Some("claude".into()),
            connected_agents: Vec::new(),
            user_commands: vec![("user.deploy_docs".into(), "Deploy Docs".into())],
            other_workspaces: Vec::new(),
            is_private_workspace: false,
            is_split_active: false,
        }
    }

    #[test]
    fn local_body_hits_keep_the_article_and_note_open_actions() {
        let mut sources = sample_sources();
        sources.reading_matches.insert(sources.reading_items[0].id);
        sources.note_matches.insert(sources.notes_meta[0].id);
        let hits = build_palette_results("unusualbodyterm", &sources);
        assert!(
            hits.iter()
                .any(|i| matches!(i.action, PaletteAction::OpenReadingItem { .. }))
        );
        assert!(
            hits.iter()
                .any(|i| matches!(i.action, PaletteAction::OpenNote { .. }))
        );
    }

    #[test]
    fn empty_query_preserves_local_fixture_order_for_input_smoke() {
        let sources = sample_sources();
        let results = build_palette_results("", &sources);
        assert!(results.len() >= 4);
        assert_eq!(
            results[0].action,
            PaletteAction::Navigate(Page::Web(Route::Journal))
        );
        assert_eq!(
            results[1].action,
            PaletteAction::Navigate(Page::Web(Route::Draft))
        );
        assert_eq!(
            results[2].action,
            PaletteAction::Navigate(Page::Web(Route::Geometry))
        );
        assert_eq!(
            results[3].action,
            PaletteAction::Navigate(Page::Web(Route::Controls))
        );
    }

    #[test]
    fn mixed_search_differentiates_literal_url_vs_web_search_and_ranks_local_sources() {
        let sources = sample_sources();

        // Literal URL puts NavigateUrl FIRST with explicit "Open URL ↵" label.
        let url_res = build_palette_results("github.com/omarchy/shell", &sources);
        assert_eq!(url_res[0].kind, PaletteItemKind::NavigateUrl);
        assert_eq!(url_res[0].enter_label, "Open URL ↵");

        // Plain query puts explicit WebSearch FIRST with "Search web ↵", then local matches.
        let search_res = build_palette_results("dmabuf", &sources);
        assert_eq!(search_res[0].kind, PaletteItemKind::WebSearch);
        assert_eq!(search_res[0].enter_label, "Search web ↵");
        assert!(
            search_res
                .iter()
                .any(|r| r.kind == PaletteItemKind::Bookmark)
        );
        assert!(
            search_res
                .iter()
                .any(|r| r.kind == PaletteItemKind::ReadingItem)
        );

        // Note match surfaces with explicit "Open note ↵" enter label.
        let note_res = build_palette_results("EDID serial", &sources);
        assert!(
            note_res
                .iter()
                .any(|r| r.kind == PaletteItemKind::Note && r.enter_label == "Open note ↵")
        );

        // Open tab match surfaces before visited history.
        let tab_res = build_palette_results("Hotplug", &sources);
        assert_eq!(tab_res[1].kind, PaletteItemKind::OpenTab);
        assert_eq!(tab_res[1].enter_label, "Switch tab ↵");
    }

    #[test]
    fn greater_prefix_narrows_strictly_to_commands_and_at_prefix_to_agents() {
        let mut sources = sample_sources();

        let cmds = build_palette_results("> copy", &sources);
        assert!(!cmds.is_empty());
        assert!(cmds.iter().all(|c| c.kind == PaletteItemKind::Command));
        assert!(cmds.iter().any(|c| c.title == "Copy address"));
        assert!(cmds.iter().any(|c| c.title == "Copy as Markdown"));

        // Lua user command is searchable via `>`.
        let user_cmds = build_palette_results("> Deploy Docs", &sources);
        assert!(
            user_cmds
                .iter()
                .any(|c| c.action == PaletteAction::RunCommand("user.deploy_docs".into()))
        );

        // Owner-only `> Check phone passkeys` command is discoverable via `>`.
        let passkey_cmds = build_palette_results("> Check phone passkeys", &sources);
        assert!(
            passkey_cmds
                .iter()
                .any(|c| c.action == PaletteAction::RunCommand("passkey.check_phone".into()))
        );

        // `> New workspace` command is discoverable via `>`.
        let ws_cmds = build_palette_results("> New workspace", &sources);
        assert!(
            ws_cmds
                .iter()
                .any(|c| c.action == PaletteAction::RunCommand("workspace.new".into()))
        );

        // `@` narrows strictly to agents; unconnected has ONLY local Omarchy default agent.
        let agents_unconnected = build_palette_results("@", &sources);
        assert_eq!(agents_unconnected.len(), 1);
        assert_eq!(agents_unconnected[0].kind, PaletteItemKind::Agent);
        assert_eq!(agents_unconnected[0].action, PaletteAction::OpenAgentTab);

        // Connected CLI sessions appear when present.
        sources.connected_agents.push(ConnectedAgentSession {
            id: "sess_1".into(),
            label: "codex-t3".into(),
            origin: "doc.qt.io".into(),
            tab_id: None,
        });
        let agents_connected = build_palette_results("@codex", &sources);
        assert_eq!(agents_connected.len(), 1);
        assert_eq!(agents_connected[0].title, "@codex-t3");
    }

    #[test]
    fn command_copy_shortcuts_and_action_titles_are_clean_user_facing() {
        assert_eq!(format_shortcut_spaced("Ctrl+Shift+C"), "Ctrl ⇧ C");
        assert_eq!(format_shortcut_spaced("Ctrl+Alt+R"), "Ctrl Alt R");
        assert_eq!(humanize_action_id("tab.back"), "Go back");
        assert_eq!(humanize_action_id("shield.set_mode"), "Shield set mode");

        for cmd in SHELL_COMMANDS {
            for forbidden in ["T3-style", "0 px jump", "GPUI Reader Mode", "Safari-style"] {
                assert!(
                    !cmd.title.contains(forbidden) && !cmd.subtitle.contains(forbidden),
                    "command {} leaked internal jargon {forbidden:?}",
                    cmd.id
                );
            }
        }
    }
}

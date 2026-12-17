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

use gpui::accesskit::Action as A11yActionKind;
use gpui::{
    Context, Entity, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, Role, div, prelude::*,
    px, rgb,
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
    pub open_tabs: Vec<PaletteTabInput>,
    pub pins: Vec<PalettePinInput>,
    pub bookmarks: Vec<BookmarkRecord>,
    pub reading_items: Vec<ReadingItemRecord>,
    pub notes_meta: Vec<NoteMetaRecord>,
    pub disk_notes: Vec<(String, String, bool)>, // (title, file_path, is_workspace)
    pub recent_visits: Vec<(String, String, String)>, // (url, title, host)
    pub search_url_template: String,
    pub default_agent_name: Option<String>,
    pub connected_agents: Vec<ConnectedAgentSession>,
    pub user_commands: Vec<(String, String)>, // (action_id, title)
}

impl PaletteSources {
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

        let bookmarks = aux_store
            .and_then(|s| s.list_bookmarks().ok())
            .unwrap_or_else(|| controller.saved_bookmarks());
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

        Self {
            open_tabs,
            pins,
            bookmarks,
            reading_items,
            notes_meta,
            disk_notes,
            recent_visits,
            search_url_template: config.browsing.search_url.clone(),
            default_agent_name,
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
    let encoded = percent_encode_query(query.trim());
    let template = search_url_template.trim();
    let url = if template.contains("{query}")
        && (template.starts_with("https://") || template.starts_with("http://"))
    {
        template.replace("{query}", &encoded)
    } else {
        format!("https://duckduckgo.com/?q={encoded}")
    };
    Page::Web(Route::Web(url))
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
        subtitle: "Copy focused page exact URL to clipboard",
        shortcut: Some("Ctrl+Shift+C"),
    },
    ShellCommandDef {
        id: "reader.toggle",
        title: "Toggle Reader Mode",
        subtitle: "Render current page natively in GPUI Reader Mode",
        shortcut: Some("Ctrl+Alt+R"),
    },
    ShellCommandDef {
        id: "reader.view",
        title: "Toggle Raw Markdown view",
        subtitle: "Switch Reader Mode between Rendered and Raw Markdown",
        shortcut: Some("Ctrl+Alt+M"),
    },
    ShellCommandDef {
        id: "page.copy_markdown",
        title: "Copy as Markdown",
        subtitle: "Extract active page as canonical GFM Markdown to clipboard",
        shortcut: Some("Ctrl+Shift+M"),
    },
    ShellCommandDef {
        id: "note.open",
        title: "Open Note editor",
        subtitle: "Open Right Panel Note tab for active page or workspace",
        shortcut: Some("Ctrl+Alt+N"),
    },
    ShellCommandDef {
        id: "note.append_selection",
        title: "Add selection to note",
        subtitle: "Append page quote + source citation to owner-only Markdown note",
        shortcut: None,
    },
    ShellCommandDef {
        id: "panel.open:agent",
        title: "Open Agent terminal",
        subtitle: "Launch lazy omarchy agent --inline inside Right Panel",
        shortcut: Some("Ctrl+Alt+A"),
    },
    ShellCommandDef {
        id: "panel.maximize",
        title: "Maximize / Restore Right Panel",
        subtitle: "Expand active Right Panel surface across content width",
        shortcut: Some("Ctrl+Alt+E"),
    },
    ShellCommandDef {
        id: "panel.toggle",
        title: "Toggle Right Panel",
        subtitle: "Show or hide the T3-style Right Panel",
        shortcut: Some("Ctrl+Alt+B"),
    },
    ShellCommandDef {
        id: "reading_list.save",
        title: "Save to Reading List",
        subtitle: "Save active page as plain .md with YAML frontmatter",
        shortcut: Some("Ctrl+Alt+D"),
    },
    ShellCommandDef {
        id: "reading_list.open",
        title: "Open Reading List",
        subtitle: "Open Right Panel Read queue",
        shortcut: Some("Ctrl+Shift+L"),
    },
    ShellCommandDef {
        id: "panel.open:saved",
        title: "Open Saved bookmarks",
        subtitle: "Search and open Saved bookmarks in Right Panel",
        shortcut: None,
    },
    ShellCommandDef {
        id: "panel.open:about",
        title: "Open About inspector",
        subtitle: "Inspect tab details, Shield posture, or Reader outline TOC",
        shortcut: None,
    },
    ShellCommandDef {
        id: "bookmark.add",
        title: "Save / Unsave Bookmark",
        subtitle: "Toggle active page in flat searchable Saved bookmarks",
        shortcut: Some("Ctrl+D"),
    },
    ShellCommandDef {
        id: "archive.visited",
        title: "Open Archive (Visited)",
        subtitle: "Open unified full-width Archive at Visited scope",
        shortcut: Some("Ctrl+H"),
    },
    ShellCommandDef {
        id: "archive.downloads",
        title: "Open Downloads Archive",
        subtitle: "Open unified full-width Archive directly at Downloads",
        shortcut: Some("Ctrl+J"),
    },
    ShellCommandDef {
        id: "overview.toggle",
        title: "Toggle Tab Overview",
        subtitle: "Open Safari-style Tab Overview grid",
        shortcut: Some("Ctrl+Shift+A"),
    },
    ShellCommandDef {
        id: "workspace.switch",
        title: "Switch Workspace",
        subtitle: "Open workspace & profile switcher dropdown",
        shortcut: Some("Ctrl+Shift+J"),
    },
    ShellCommandDef {
        id: "rail.toggle",
        title: "Toggle Left Rail",
        subtitle: "Fold or unfold the vertical left rail (0 px jump)",
        shortcut: Some("Ctrl+Shift+B"),
    },
    ShellCommandDef {
        id: "pin.toggle",
        title: "Pin / Unpin active tab",
        subtitle: "Pin or unpin the active tab in the vertical left rail",
        shortcut: None,
    },
    ShellCommandDef {
        id: "tab.open",
        title: "New Tab",
        subtitle: "Open a fresh browser tab",
        shortcut: Some("Ctrl+T"),
    },
    ShellCommandDef {
        id: "tab.close",
        title: "Close Tab",
        subtitle: "Close active tab and return focus cleanly",
        shortcut: Some("Ctrl+W"),
    },
    ShellCommandDef {
        id: "tab.reload",
        title: "Reload Tab",
        subtitle: "Reload active tab",
        shortcut: Some("Ctrl+R"),
    },
    ShellCommandDef {
        id: "media.mute",
        title: "Mute / Unmute active tab",
        subtitle: "Toggle live audio mute on the focused tab",
        shortcut: Some("Alt+Shift+M"),
    },
    ShellCommandDef {
        id: "shield.zap",
        title: "Element Zapper (Shield)",
        subtitle: "Open About tab Element Zapper to hide CSS selectors permanently",
        shortcut: None,
    },
    ShellCommandDef {
        id: "bookmarks.import_html",
        title: "Import Bookmarks HTML (Netscape)",
        subtitle: "Import Netscape Bookmark HTML file into Saved bookmarks",
        shortcut: None,
    },
    ShellCommandDef {
        id: "bookmarks.export_html",
        title: "Export Bookmarks HTML (Netscape)",
        subtitle: "Export Saved bookmarks and pins to Netscape Bookmark HTML",
        shortcut: None,
    },
    ShellCommandDef {
        id: "config.reload",
        title: "Reload Lua configuration",
        subtitle: "Validate and atomically reload ~/.config/omasium/config.lua",
        shortcut: None,
    },
];

fn build_command_items(query: &str, user_commands: &[(String, String)]) -> Vec<PaletteItem> {
    let mut items = Vec::new();
    let mut seen_ids = std::collections::BTreeSet::new();

    for cmd in SHELL_COMMANDS {
        seen_ids.insert(cmd.id.to_owned());
        if let Some(m) = score_match(query, cmd.title, &format!("{} {}", cmd.id, cmd.subtitle)) {
            items.push(PaletteItem {
                kind: PaletteItemKind::Command,
                title: cmd.title.to_owned(),
                subtitle: format!("{} · {}", cmd.id, cmd.subtitle),
                enter_label: PaletteItemKind::Command.enter_label(),
                shortcut: cmd.shortcut.map(str::to_owned),
                action: PaletteAction::RunCommand(cmd.id.to_owned()),
                score: 500 + m,
            });
        }
    }

    // User-defined Lua commands (`config.commands`).
    for (id, title) in user_commands {
        if !seen_ids.insert(id.clone()) {
            continue;
        }
        if let Some(m) = score_match(query, title, id) {
            items.push(PaletteItem {
                kind: PaletteItemKind::Command,
                title: title.clone(),
                subtitle: format!("{id} · Lua user command"),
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
        if let Some(m) = score_match(query, id, &spec.summary) {
            items.push(PaletteItem {
                kind: PaletteItemKind::Command,
                title: id.to_owned(),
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
        _ => "Omarchy Agent (choose default)".to_owned(),
    };
    let default_sub = match sources.default_agent_name.as_deref() {
        Some(_) => "omarchy agent --inline · scoped to open page, workspace & project".to_owned(),
        None => "No default agent configured · open Agent tab to choose default".to_owned(),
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
                subtitle: format!("Connected CLI session · {}", session.origin),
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
        PaletteMode::Commands => return build_command_items(query, &sources.user_commands),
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
            title: addr.clone(),
            subtitle: format!("Navigate directly to {addr}"),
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
            subtitle: format!("Web search via {engine_host} · no remote query suggestions"),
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
        if let Some(m) = score_match(query, &item.title, &secondary) {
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
        if let Some(m) = score_match(query, &note.title, &sub) {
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
        if let Some(m) = score_match(query, &label, url) {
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

    ranked.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.title.cmp(&b.title)));
    let mut out = Vec::with_capacity(MAX_PALETTE_RESULTS);
    out.push(primary_row);
    out.extend(ranked.into_iter().take(MAX_PALETTE_RESULTS - 1));
    out
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for &byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

/// Render the `Ctrl+K` / `Ctrl+Shift+P` mixed search & command palette modal card.
#[allow(clippy::too_many_arguments)]
pub fn render_palette_card(
    query: &str,
    items: &[PaletteItem],
    selected_idx: usize,
    input_entity: &Entity<InputState>,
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
    let active_enter_label = items
        .get(active_idx)
        .map_or("Enter", |item| item.enter_label);

    let mode_chip =
        |id: &'static str, label: &'static str, target_prefix: &'static str, active: bool| {
            div()
                .id(id)
                .role(Role::Button)
                .cursor_pointer()
                .px(px(6.))
                .py(px(2.))
                .rounded(px(4.))
                .text_size(px(10.))
                .bg(rgb(if active { theme.selection } else { theme.field }))
                .text_color(rgb(if active {
                    theme.accent
                } else {
                    theme.secondary
                }))
                .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                .on_any_mouse_down(
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        if event.button == MouseButton::Left {
                            this.set_palette_query(target_prefix.to_owned(), window, cx);
                        }
                    }),
                )
                .child(label)
        };

    let rows: Vec<PaletteItem> = items.to_vec();

    div()
        .id("browser-overlay-card")
        .role(Role::Dialog)
        .aria_label("Command palette")
        .a11y_synthetic_children(|builder| {
            builder.parent_node().set_modal();
        })
        .w(px(580.))
        .max_w(px(640.))
        .p(px(14.))
        .rounded(px(8.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.accent))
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
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .id("browser-overlay-heading")
                        .role(Role::Heading)
                        .aria_label("Command palette")
                        .text_size(px(theme.size + 1.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(match mode {
                            PaletteMode::Mixed => "Command & Search Palette",
                            PaletteMode::Commands => "> Commands",
                            PaletteMode::Agents => "@ Agents",
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(mode_chip(
                            "palette-mode-all",
                            "All",
                            "",
                            mode == PaletteMode::Mixed,
                        ))
                        .child(mode_chip(
                            "palette-mode-cmd",
                            "> Commands",
                            "> ",
                            mode == PaletteMode::Commands,
                        ))
                        .child(mode_chip(
                            "palette-mode-agent",
                            "@ Agents",
                            "@",
                            mode == PaletteMode::Agents,
                        )),
                ),
        )
        .child(
            div()
                .w_full()
                .px(px(8.))
                .py(px(5.))
                .rounded(px(5.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.accent))
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().text_color(rgb(theme.accent)).child(match mode {
                    PaletteMode::Mixed => "⌕",
                    PaletteMode::Commands => ">",
                    PaletteMode::Agents => "@",
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(SearchInput::new(input_entity)),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(10.))
                        .text_color(rgb(theme.secondary))
                        .child(active_enter_label),
                ),
        )
        .child(
            div()
                .id("palette-results")
                .max_h(px(340.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(3.))
                .map(|list| {
                    if rows.is_empty() {
                        list.child(
                            div()
                                .py(px(18.))
                                .text_color(rgb(theme.secondary))
                                .child("No matching results."),
                        )
                    } else {
                        list.children(rows.into_iter().enumerate().map(|(idx, item)| {
                            let is_selected = idx == active_idx;
                            let action = item.action.clone();
                            let badge = item.kind.badge();
                            let enter_label = item.enter_label;
                            let title = item.title;
                            let subtitle = item.subtitle;
                            let shortcut = item.shortcut;
                            div()
                                .id(("palette-row", idx))
                                .role(Role::Button)
                                .aria_label(title.clone())
                                .cursor_pointer()
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(px(5.))
                                .border_1()
                                .border_color(rgb(if is_selected {
                                    theme.accent
                                } else {
                                    theme.background
                                }))
                                .bg(rgb(if is_selected {
                                    theme.selection
                                } else {
                                    theme.background
                                }))
                                .hover(|s| s.bg(rgb(theme.selection)))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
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
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .flex_none()
                                                .px(px(5.))
                                                .py(px(1.))
                                                .rounded(px(3.))
                                                .bg(rgb(theme.field))
                                                .text_size(px(10.))
                                                .text_color(rgb(if is_selected {
                                                    theme.accent
                                                } else {
                                                    theme.secondary
                                                }))
                                                .child(badge),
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
                                                        .when(is_selected, |t| {
                                                            t.font_weight(FontWeight::SEMIBOLD)
                                                        })
                                                        .text_color(rgb(theme.foreground))
                                                        .child(title),
                                                )
                                                .when(!subtitle.is_empty(), |col| {
                                                    col.child(
                                                        div()
                                                            .truncate()
                                                            .text_size(px(10.))
                                                            .text_color(rgb(theme.secondary))
                                                            .child(subtitle),
                                                    )
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .when_some(shortcut, |right, sc| {
                                            right.child(
                                                div()
                                                    .px(px(4.))
                                                    .py(px(1.))
                                                    .rounded(px(3.))
                                                    .bg(rgb(theme.field))
                                                    .text_size(px(10.))
                                                    .text_color(rgb(theme.secondary))
                                                    .child(sc),
                                            )
                                        })
                                        .child(
                                            div()
                                                .text_size(px(10.))
                                                .text_color(rgb(if is_selected {
                                                    theme.accent
                                                } else {
                                                    theme.secondary
                                                }))
                                                .child(enter_label),
                                        ),
                                )
                        }))
                    }
                }),
        )
        .child(
            div()
                .pt(px(4.))
                .border_t_1()
                .border_color(rgb(theme.border))
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(10.))
                .text_color(rgb(theme.secondary))
                .child("↑ ↓ choose · > commands · @ agents · Enter run · Esc dismiss")
                .child(
                    div()
                        .id("overlay-dismiss")
                        .role(Role::Button)
                        .aria_label("Dismiss overlay")
                        .cursor_pointer()
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(4.))
                        .bg(rgb(theme.selection))
                        .text_color(rgb(theme.foreground))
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
        }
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
}

//! Ground-up Omarchy-native Right Siderail (`Fable 5.2`, `docs/right-panel.md`).
//!
//! Architecture:
//! - **Two-line semantic tile deck** at drawer widths (`280–520 px`):
//!   - Page line (`About · Note · Agent`) + `⤢` Maximize + `×` Close (aligned directly
//!     under the top bar's `⌕` and `◨•` controls).
//!   - Library line (`Read · Saved · History · Downloads`), ALWAYS labeled so zero
//!     tiles ever collapse into unlabeled mystery icons.
//!   - Collapses cleanly to a single left-aligned row with a `1×14` hairline divider
//!     when Maximized (`Ctrl+Alt+E`).
//! - **0 px horizontal right chrome when closed.**
//! - Built on [`super::panel_kit`] so every card, disclosure, segmented control, search
//!   field, chip, row, progress bar, and empty state shares one calm Omarchy rhythm.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, Entity, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, Role, SharedString, div, prelude::*, px, rgb, rgba,
};
use gpui_base::input::{Input as FilterInput, InputState, Textarea, TextareaState};
use omasium::geometry::{PageBounds, PageGeometry, PopupPlacement};
use omasium::pointer::CursorKind;
use omasium_config::{PanelConfig, PanelDockMode, PanelTab, ShieldMode as ConfigShieldMode};
use omasium_core::{PinId, Ulid};
use omasium_extract::{Confidence, DocumentAst, HeadingOutlineEntry};
use omasium_notes::{NoteAccessContext, NoteDocument, NoteKey, NoteScope, NotesError, NotesStore};
use omasium_ram::{
    BrowserMemoryStatus, MemoryPreset, PressureLevel, TabMemoryExplanation, bytes_to_mib,
};
use omasium_store::{
    BookmarkRecord, DownloadRecord, DownloadState, ReadingItemRecord, ReadingStatus, ShieldMode,
    SitePermissionDecision, SitePermissionRecord,
};

use crate::{Shell, Theme};

use super::agent_tab::{AgentTabController, render_agent_tab};
use super::archive::{ArchiveEntry, ArchiveScope, format_hhmm, strip_url_scheme};
use super::cef_engine::{LiveDownloadItem, ProfileItem, ViewShieldSnapshot};
use super::desktop_drag::{DownloadDragGhost, DownloadDragPayload};
use super::extensions::{ExtensionsSnapshot, site_access_label};
use super::icons::{Icon, icon_svg, keybind_tooltip, render_site_favicon};
use super::layout::{
    PanelPresentation, RIGHT_PANEL_AGENT_WIDTH, RIGHT_PANEL_WIDTH, clamp_right_panel_width,
};
use super::origin::{
    OriginSecurity, canonical_url, classify_origin, host_from_url, tab_display_label,
};
use super::panel_kit::{
    self as kit, download_eta_secs, file_extension_badge, format_eta_compact, history_bucket,
};
use super::permissions::{permission_display_label, permission_icon};
use super::reader_view::{parse_markdown_to_extract_result, render_document_ast_blocks};
use super::shortcuts::catalog_action_summary;
use super::sync_bridge::LiveSyncSnapshot;

/// Human-readable short label for each configured Right Panel tab.
#[must_use]
pub const fn panel_tab_label(tab: PanelTab) -> &'static str {
    match tab {
        PanelTab::About => "About",
        PanelTab::Note => "Note",
        PanelTab::Read => "Read",
        PanelTab::Saved => "Saved",
        PanelTab::Agent => "Agent",
    }
}

/// Surface rendered inside the Right Panel, wrapping `omasium_config::PanelTab`
/// plus the dedicated `History` and `Downloads` library surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RightPanelSurface {
    Tab(PanelTab),
    History,
    Downloads,
}

impl RightPanelSurface {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tab(tab) => panel_tab_label(tab),
            Self::History => "History",
            Self::Downloads => "Downloads",
        }
    }

    #[must_use]
    pub const fn icon(self) -> Icon {
        match self {
            Self::Tab(PanelTab::About) => Icon::Info,
            Self::Tab(PanelTab::Note) => Icon::Note,
            Self::Tab(PanelTab::Read) => Icon::Reader,
            Self::Tab(PanelTab::Saved) => Icon::Bookmark,
            Self::Tab(PanelTab::Agent) => Icon::Terminal,
            Self::History => Icon::History,
            Self::Downloads => Icon::Download,
        }
    }

    #[must_use]
    pub const fn shortcut(self) -> Option<&'static str> {
        match self {
            Self::Tab(PanelTab::Note) => Some("Ctrl Alt N"),
            Self::Tab(PanelTab::Read) => Some("Ctrl ⇧ L"),
            Self::Tab(PanelTab::Agent) => Some("Ctrl Alt A"),
            // History & Downloads stay honest: `Ctrl+H` / `Ctrl+J` open full-page Archive.
            Self::Tab(PanelTab::About | PanelTab::Saved) | Self::History | Self::Downloads => None,
        }
    }

    /// True if this surface belongs to the Page group (`About · Note · Agent`) vs
    /// the Library group (`Read · Saved · History · Downloads`).
    #[must_use]
    pub const fn is_page_surface(self) -> bool {
        matches!(
            self,
            Self::Tab(PanelTab::About | PanelTab::Note | PanelTab::Agent)
        )
    }
}

/// Pure responsive density mode for the Right Siderail surface switcher (`Fable 5.2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitcherDensity {
    /// `280–299 px`: two lines, labels + badges only (no icons).
    LabelsOnly,
    /// `300–379 px`: two lines, Page line gets icon + label, Library line gets label + badges.
    PageIconsOnly,
    /// `380–520 px`: two lines, both lines get icon + label + badges.
    AllIcons,
    /// Maximized (`Ctrl+Alt+E`): single left-aligned row with hairline group divider.
    SingleRowMaximized,
}

/// Indexed list of surfaces belonging to one semantic group in the tile deck.
pub type SurfaceGroup = Vec<(usize, RightPanelSurface)>;

impl SwitcherDensity {
    #[must_use]
    pub fn for_width(effective_width: f32, is_maximized: bool) -> Self {
        if is_maximized {
            Self::SingleRowMaximized
        } else if effective_width < 300.0 {
            Self::LabelsOnly
        } else if effective_width < 380.0 {
            Self::PageIconsOnly
        } else {
            Self::AllIcons
        }
    }

    #[must_use]
    pub const fn show_page_icons(self) -> bool {
        !matches!(self, Self::LabelsOnly)
    }

    #[must_use]
    pub const fn show_library_icons(self) -> bool {
        matches!(self, Self::AllIcons | Self::SingleRowMaximized)
    }
}

/// Quantization step (logical px) for CEF `Control::Resize` emissions while drag-resizing.
pub const DRAG_RESIZE_QUANTUM_PX: f32 = 8.0;

/// Minimum interval between CEF `Control::Resize` emissions during drag-resize (`<= 15 Hz`).
pub const DRAG_RESIZE_MIN_INTERVAL: Duration = Duration::from_millis(67);

/// Coalesces rapid left-edge panel drag resizes into `8 px` steps at `<= 15 Hz`
/// while preserving an exact final pixel flush on mouse-up.
#[derive(Clone, Debug, Default)]
pub struct DragResizeCoalescer {
    last_emitted_at: Option<Instant>,
    last_quantized_width: Option<i32>,
    last_quantized_height: Option<i32>,
    pending_exact: Option<(PageBounds, f32)>,
}

impl DragResizeCoalescer {
    #[must_use]
    pub fn quantize_bounds(bounds: PageBounds) -> PageBounds {
        let q_w =
            ((bounds.width / DRAG_RESIZE_QUANTUM_PX).round() * DRAG_RESIZE_QUANTUM_PX).max(1.0);
        let q_h = bounds.height.max(1.0);
        PageBounds::new(bounds.x, bounds.y, q_w, q_h)
    }

    pub fn on_drag_measure(
        &mut self,
        exact: PageBounds,
        scale: f32,
        now: Instant,
    ) -> Option<PageBounds> {
        self.pending_exact = Some((exact, scale));
        let quantized = Self::quantize_bounds(exact);
        let qw = quantized.width.round() as i32;
        let qh = quantized.height.round() as i32;
        if self.last_quantized_width == Some(qw) && self.last_quantized_height == Some(qh) {
            return None;
        }
        if let Some(prev) = self.last_emitted_at
            && now.saturating_duration_since(prev) < DRAG_RESIZE_MIN_INTERVAL
        {
            return None;
        }
        self.last_emitted_at = Some(now);
        self.last_quantized_width = Some(qw);
        self.last_quantized_height = Some(qh);
        Some(quantized)
    }

    pub fn finish_drag(&mut self) -> Option<(PageBounds, f32)> {
        self.last_emitted_at = None;
        self.last_quantized_width = None;
        self.last_quantized_height = None;
        self.pending_exact.take()
    }

    #[cfg(test)]
    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.pending_exact.is_some()
    }

    pub fn reset(&mut self) {
        self.last_emitted_at = None;
        self.last_quantized_width = None;
        self.last_quantized_height = None;
        self.pending_exact = None;
    }
}

/// Pure, testable window-level state for the Right Siderail.
#[derive(Clone, Debug)]
pub struct RightPanelState {
    pub open: bool,
    pub active_tab: PanelTab,
    pub active_surface: RightPanelSurface,
    pub tabs: Vec<PanelTab>,
    pub width: f32,
    pub user_resized: bool,
    pub maximized: bool,
    pub dock_mode: PanelDockMode,
    pub last_presentation: PanelPresentation,
    pub resize_drag: Option<(f32, f32)>,
    pub resize_coalescer: DragResizeCoalescer,
    // About disclosures (collapsed by default in drawer so About fits above the fold; auto-open when Maximized)
    pub engine_diagnostics_expanded: bool,
    pub about_memory_expanded: bool,
    pub about_extensions_expanded: bool,
    pub about_sync_expanded: bool,
    pub about_zapper_expanded: bool,
    pub about_blocked_expanded: bool,
    pub about_permissions_expanded: bool,
    // Note tab state (`BWB-1520`)
    pub note_scope: NoteScope,
    pub note_current_key: Option<NoteKey>,
    pub note_current_path: Option<PathBuf>,
    pub note_last_mtime_ms: Option<u64>,
    pub note_dirty: bool,
    pub note_preview_cache: Option<(String, Arc<DocumentAst>)>,
    pub note_pending_private_consent: bool,
    pub note_status_message: Option<String>,
    // Read tab state
    pub read_status_filter: Option<ReadingStatus>,
    // Saved tab state
    pub saved_tag_filter: Option<String>,
    pub creating_bookmark_folder: bool,
    pub new_bookmark_folder_error: Option<String>,
    pub collapsed_bookmark_folders: BTreeSet<String>,
    pub editing_bookmark_folder_id: Option<Ulid>,
    pub editing_active_bookmark_folder: bool,
}

impl Default for RightPanelState {
    fn default() -> Self {
        Self::from_config(&PanelConfig::default())
    }
}

impl RightPanelState {
    #[must_use]
    pub fn from_config(cfg: &PanelConfig) -> Self {
        let tabs = sanitize_panel_tabs(&cfg.tabs);
        let active_tab = tabs.first().copied().unwrap_or(PanelTab::About);
        Self {
            open: false,
            active_tab,
            active_surface: RightPanelSurface::Tab(active_tab),
            tabs,
            width: clamp_right_panel_width(cfg.width as f32),
            user_resized: (cfg.width as f32 - RIGHT_PANEL_WIDTH).abs() > f32::EPSILON,
            maximized: false,
            dock_mode: cfg.dock,
            last_presentation: PanelPresentation::Closed,
            resize_drag: None,
            resize_coalescer: DragResizeCoalescer::default(),
            engine_diagnostics_expanded: false,
            about_memory_expanded: false,
            about_extensions_expanded: false,
            about_sync_expanded: false,
            about_zapper_expanded: false,
            about_blocked_expanded: false,
            about_permissions_expanded: false,
            note_scope: NoteScope::Page,
            note_current_key: None,
            note_current_path: None,
            note_last_mtime_ms: None,
            note_dirty: false,
            note_preview_cache: None,
            note_pending_private_consent: false,
            note_status_message: None,
            read_status_filter: None,
            saved_tag_filter: None,
            creating_bookmark_folder: false,
            new_bookmark_folder_error: None,
            collapsed_bookmark_folders: BTreeSet::new(),
            editing_bookmark_folder_id: None,
            editing_active_bookmark_folder: false,
        }
    }

    pub fn apply_config(&mut self, cfg: &PanelConfig) {
        self.tabs = sanitize_panel_tabs(&cfg.tabs);
        if !self.tabs.contains(&self.active_tab) {
            self.active_tab = self.tabs.first().copied().unwrap_or(PanelTab::About);
            if matches!(self.active_surface, RightPanelSurface::Tab(_)) {
                self.active_surface = RightPanelSurface::Tab(self.active_tab);
            }
        }
        self.dock_mode = cfg.dock;
        if self.resize_drag.is_none() {
            self.width = clamp_right_panel_width(cfg.width as f32);
        }
    }

    pub fn update_note_preview_cache(&mut self, text: &str, title: &str, url: Option<&str>) {
        if let Some((ref cached_text, _)) = self.note_preview_cache
            && cached_text == text
        {
            return;
        }
        let parsed = parse_markdown_to_extract_result(text, title, url);
        self.note_preview_cache = Some((text.to_owned(), Arc::new(parsed.document)));
    }

    pub fn toggle(&mut self) -> bool {
        self.open = !self.open;
        if !self.open {
            self.maximized = false;
            self.last_presentation = PanelPresentation::Closed;
        }
        self.open
    }

    pub fn close(&mut self) {
        self.open = false;
        self.maximized = false;
        self.resize_drag = None;
        self.resize_coalescer.reset();
        self.last_presentation = PanelPresentation::Closed;
    }

    pub fn open_tab(&mut self, tab: PanelTab) {
        self.open = true;
        self.active_tab = tab;
        self.active_surface = RightPanelSurface::Tab(tab);
        if tab == PanelTab::Agent && !self.user_resized && self.width < RIGHT_PANEL_AGENT_WIDTH {
            self.width = clamp_right_panel_width(RIGHT_PANEL_AGENT_WIDTH);
        }
    }

    pub fn open_history(&mut self) {
        self.open = true;
        self.active_surface = RightPanelSurface::History;
    }

    pub fn open_downloads(&mut self) {
        self.open = true;
        self.active_surface = RightPanelSurface::Downloads;
    }

    pub fn select_surface(&mut self, surface: RightPanelSurface) {
        match surface {
            RightPanelSurface::Tab(tab) => self.open_tab(tab),
            RightPanelSurface::History => self.open_history(),
            RightPanelSurface::Downloads => self.open_downloads(),
        }
    }

    #[must_use]
    pub const fn is_downloads_open(&self) -> bool {
        self.open && matches!(self.active_surface, RightPanelSurface::Downloads)
    }

    /// Flat canonical ordering: `About, Note, Read, Saved, History, Downloads, Agent`.
    #[must_use]
    pub fn ordered_surfaces(&self) -> Vec<RightPanelSurface> {
        let mut out = Vec::with_capacity(self.tabs.len() + 2);
        let mut inserted_extra = false;
        for &tab in &self.tabs {
            if tab == PanelTab::Agent && !inserted_extra {
                out.push(RightPanelSurface::History);
                out.push(RightPanelSurface::Downloads);
                inserted_extra = true;
            }
            out.push(RightPanelSurface::Tab(tab));
        }
        if !inserted_extra {
            out.push(RightPanelSurface::History);
            out.push(RightPanelSurface::Downloads);
        }
        out
    }

    /// Partition [`ordered_surfaces`](Self::ordered_surfaces) into semantic Page
    /// (`About · Note · Agent`) and Library (`Read · Saved · History · Downloads`) groups,
    /// preserving each tile's original flat index for stable `id(("panel-tab", idx))`.
    #[must_use]
    pub fn surface_groups(&self) -> (SurfaceGroup, SurfaceGroup) {
        let mut page = Vec::new();
        let mut library = Vec::new();
        for (idx, surface) in self.ordered_surfaces().into_iter().enumerate() {
            if surface.is_page_surface() {
                page.push((idx, surface));
            } else {
                library.push((idx, surface));
            }
        }
        (page, library)
    }

    pub fn toggle_maximize(&mut self) -> bool {
        if !self.open {
            self.open = true;
            self.maximized = true;
        } else {
            self.maximized = !self.maximized;
        }
        self.maximized
    }

    pub fn restore_from_maximize(&mut self) -> bool {
        if self.open && self.maximized {
            self.maximized = false;
            true
        } else {
            false
        }
    }

    pub fn set_width(&mut self, width: f32) {
        self.width = clamp_right_panel_width(width);
        self.user_resized = true;
    }

    pub fn record_presentation(&mut self, presentation: PanelPresentation) {
        if matches!(
            presentation,
            PanelPresentation::Closed | PanelPresentation::Docked | PanelPresentation::Overlay
        ) {
            self.last_presentation = presentation;
        }
    }
}

fn sanitize_panel_tabs(tabs: &[PanelTab]) -> Vec<PanelTab> {
    let mut out = Vec::new();
    for &t in tabs {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    if out.is_empty() {
        return vec![
            PanelTab::About,
            PanelTab::Note,
            PanelTab::Read,
            PanelTab::Saved,
            PanelTab::Agent,
        ];
    }
    out
}

// ---------------------------------------------------------------------------
// Owner-Only Notes Helpers (`BWB-1520` & Private Consent Guard)
// ---------------------------------------------------------------------------

#[must_use]
pub fn resolve_page_note_key(raw_url: &str, pin_id: Option<PinId>) -> Option<NoteKey> {
    NoteKey::for_page_or_pin(raw_url, pin_id).ok()
}

pub fn resolve_active_note_key(
    scope: NoteScope,
    raw_url: &str,
    pin_id: Option<PinId>,
    workspace_name: &str,
) -> Result<NoteKey, String> {
    match scope {
        NoteScope::Page => NoteKey::for_page_or_pin(raw_url, pin_id)
            .map_err(|_| "Page notes attach to web URLs or pinned tabs.".to_owned()),
        NoteScope::Workspace => {
            let name = if workspace_name.trim().is_empty() {
                "main"
            } else {
                workspace_name
            };
            NoteKey::for_workspace(name).map_err(|err| err.to_string())
        }
    }
}

#[must_use]
pub fn page_has_note(notes_store: &NotesStore, raw_url: &str, pin_id: Option<PinId>) -> bool {
    let Some(key) = resolve_page_note_key(raw_url, pin_id) else {
        return false;
    };
    notes_store.has_note(&key)
}

pub fn save_note_with_privacy_guard(
    notes_store: &NotesStore,
    key: &NoteKey,
    content: &str,
    is_private: bool,
    explicit_private_consent: bool,
) -> Result<NoteDocument, NotesError> {
    let ctx = if is_private {
        NoteAccessContext::local_owner_private(explicit_private_consent)
    } else {
        NoteAccessContext::local_owner()
    };
    notes_store.write_note(&ctx, key, content)
}

pub fn open_note_in_external_editor(path: &Path) -> Result<String, String> {
    let editor = env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env::var("EDITOR").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "xdg-open".to_owned());

    let mut parts = editor.split_whitespace();
    let Some(prog) = parts.next() else {
        return Err("No $EDITOR configured".to_owned());
    };
    let args: Vec<&str> = parts.collect();

    Command::new(prog)
        .args(args)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("Failed to launch `{prog}`: {err}"))?;

    Ok(prog.to_owned())
}

// ---------------------------------------------------------------------------
// Saved Bookmarks & Reading List Filter Helpers
// ---------------------------------------------------------------------------

#[must_use]
pub fn extract_bookmark_path_chips(bookmarks: &[BookmarkRecord]) -> Vec<String> {
    let mut chips = BTreeSet::new();
    for bm in bookmarks {
        for part in bm.path_tags.split([',', ';', ' ']) {
            let trimmed = part.trim().trim_matches('/');
            if !trimmed.is_empty() {
                chips.insert(trimmed.to_owned());
            }
        }
    }
    chips.into_iter().collect()
}

#[must_use]
pub fn filter_bookmarks<'a>(
    bookmarks: &'a [BookmarkRecord],
    query: &str,
    tag_filter: Option<&str>,
) -> Vec<&'a BookmarkRecord> {
    let q = query.trim().to_ascii_lowercase();
    bookmarks
        .iter()
        .filter(|bm| {
            if let Some(tag) = tag_filter {
                if tag == "__unfiled__" {
                    let (folder_path, _) = omasium_library::decode_path_tags(&bm.path_tags);
                    if !folder_path.is_empty() {
                        return false;
                    }
                } else {
                    let (folder_path, _) = omasium_library::decode_path_tags(&bm.path_tags);
                    let matches_folder = folder_path.eq_ignore_ascii_case(tag)
                        || folder_path
                            .to_ascii_lowercase()
                            .strip_prefix(&tag.to_ascii_lowercase())
                            .is_some_and(|rest| rest.starts_with('/'));
                    let has_tag = matches_folder
                        || bm
                            .path_tags
                            .split([',', ';', ' '])
                            .any(|p| p.trim().trim_matches('/').eq_ignore_ascii_case(tag));
                    if !has_tag {
                        return false;
                    }
                }
            }
            if q.is_empty() {
                return true;
            }
            bm.title.to_ascii_lowercase().contains(&q)
                || bm.url.to_ascii_lowercase().contains(&q)
                || bm.canonical_url.to_ascii_lowercase().contains(&q)
                || bm.path_tags.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Inspector & Right Panel Render Data Snapshot
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ReaderOutlineSummary {
    pub headings: Vec<HeadingOutlineEntry>,
    pub selected_heading: Option<usize>,
    pub adapter: &'static str,
    pub confidence: Confidence,
    pub word_count: usize,
    pub reading_time_min: u32,
    #[allow(dead_code)]
    pub stripped_nodes: usize,
    #[allow(dead_code)]
    pub omitted_frames: usize,
    pub is_offline: bool,
    #[allow(dead_code)]
    pub cef_hidden: bool,
}

#[derive(Clone)]
pub struct RightPanelInfo {
    pub title: String,
    pub url: String,
    pub profile: String,
    pub workspace: String,
    pub is_private: bool,
    pub is_pinned: bool,
    pub is_bookmarked: bool,
    pub has_note: bool,
    #[allow(dead_code)]
    pub can_go_back: bool,
    #[allow(dead_code)]
    pub can_go_forward: bool,
    pub document: u64,
    pub tab_count: usize,
    pub frame_info: String,
    pub geometry: Option<PageGeometry>,
    pub popup: Option<PopupPlacement>,
    pub cursor: CursorKind,
    pub captured: bool,
    pub shield_mode: ShieldMode,
    #[allow(dead_code)]
    pub shield_has_override: bool,
    pub shield_snapshot: Option<ViewShieldSnapshot>,
    pub vault_backend_label: String,
    pub site_passthrough_summary: String,
    pub site_routing_rule: Option<String>,
    pub reader_outline: Option<ReaderOutlineSummary>,
    pub reading_items: Vec<ReadingItemRecord>,
    pub bookmarks: Vec<BookmarkRecord>,
    pub bookmark_folders: Vec<String>,
    pub active_bookmark: Option<BookmarkRecord>,
    pub note_text: String,
    pub read_query: String,
    pub saved_query: String,
    pub history_query: String,
    pub downloads_query: String,
    pub now_wall_ms: i64,
    pub visited_entries: Vec<ArchiveEntry>,
    pub live_downloads: Vec<LiveDownloadItem>,
    pub persisted_downloads: Vec<DownloadRecord>,
    pub devtools_open: bool,
    pub profiles: Vec<ProfileItem>,
    pub workspace_assigned_profile_id: Option<omasium_core::ProfileId>,
    pub active_workspace_is_named: bool,
    pub site_permissions: Vec<SitePermissionRecord>,
    pub memory_status: BrowserMemoryStatus,
    pub active_tab_memory: Option<TabMemoryExplanation>,
    pub extensions: ExtensionsSnapshot,
    pub sync: LiveSyncSnapshot,
}

#[must_use]
pub const fn config_shield_to_store(mode: ConfigShieldMode) -> ShieldMode {
    match mode {
        ConfigShieldMode::Off => ShieldMode::Off,
        ConfigShieldMode::Standard => ShieldMode::Standard,
        ConfigShieldMode::Strict => ShieldMode::Strict,
    }
}

fn humanize_reader_summary(outline: &ReaderOutlineSummary) -> String {
    let mode_label = match outline.adapter {
        "markdown" | "offline" => "Markdown",
        "full" => "Full page",
        _ => "Article",
    };
    let conf_label = match outline.confidence {
        Confidence::High => "high confidence",
        Confidence::Medium => "medium confidence",
        Confidence::Low => "low confidence",
    };
    let suffix = if outline.is_offline {
        " · Offline"
    } else {
        ""
    };
    format!(
        "{mode_label} · {conf_label} · {} words · {} min{suffix}",
        outline.word_count,
        outline.reading_time_min.max(1)
    )
}

// ---------------------------------------------------------------------------
// Top-level Right Panel Renderer + Two-Line Semantic Tile Deck
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn render_right_panel(
    shell: &Shell,
    info: RightPanelInfo,
    panel: &RightPanelState,
    presentation: PanelPresentation,
    effective_width: f32,
    panel_focus: &FocusHandle,
    note_textarea: &Entity<TextareaState>,
    read_filter: &Entity<InputState>,
    saved_filter: &Entity<InputState>,
    bookmark_folder_input: &Entity<InputState>,
    history_filter: &Entity<InputState>,
    downloads_filter: &Entity<InputState>,
    zap_selector_input: &Entity<InputState>,
    extension_path_input: &Entity<InputState>,
    agent: &AgentTabController,
    agent_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let is_overlay = presentation == PanelPresentation::Overlay;
    let is_maximized = presentation == PanelPresentation::Maximized;
    let active_surface = panel.active_surface;
    let density = SwitcherDensity::for_width(effective_width, is_maximized);
    let (page_group, library_group) = panel.surface_groups();
    let focus_handle = panel_focus.clone();
    let hover_bg = theme.hover_fill();
    let active_tile_bg = Theme::mix_rgb(theme.field, theme.selection, 0.55);

    let unread_read_count = info
        .reading_items
        .iter()
        .filter(|r| r.status == ReadingStatus::Unread)
        .count();
    let active_dl_count = info
        .live_downloads
        .iter()
        .filter(|d| matches!(d.state, DownloadState::InProgress | DownloadState::Paused))
        .count();
    let has_note = info.has_note;

    let build_tile = |idx: usize, surface: RightPanelSurface, show_icon: bool, compact_px: f32| {
        let is_active = surface == active_surface;
        let label = surface.label();
        let icon_color = if is_active { theme.accent } else { theme.muted };
        let text_color = if is_active {
            theme.foreground
        } else {
            theme.muted
        };
        let count_badge: Option<(String, u32)> = match surface {
            RightPanelSurface::Tab(PanelTab::Read) if unread_read_count > 0 => Some((
                unread_read_count.to_string(),
                if is_active {
                    theme.foreground
                } else {
                    theme.muted
                },
            )),
            RightPanelSurface::Downloads if active_dl_count > 0 => {
                Some((active_dl_count.to_string(), theme.accent))
            }
            _ => None,
        };
        let show_note_dot = matches!(surface, RightPanelSurface::Tab(PanelTab::Note)) && has_note;

        div()
            .id(("panel-tab", idx))
            .role(Role::Button)
            .aria_label(format!("{label} tab"))
            .flex_none()
            .h(px(24.))
            .px(px(compact_px))
            .rounded(px(6.))
            .border_1()
            .border_color(if is_active {
                rgb(theme.border)
            } else {
                rgba(0x00000000)
            })
            .when(is_active, |el| el.bg(rgb(active_tile_bg)))
            // Always register `.hover(...)` unconditionally so GPUI keeps `hover_state`
            // updated across active/inactive transitions instead of preserving stale
            // hover text color on the previously clicked tile.
            .hover(move |s| {
                if is_active {
                    s
                } else {
                    s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground))
                }
            })
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .text_size(px(theme.text_meta()))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(text_color))
            .tooltip(keybind_tooltip(label, surface.shortcut(), theme))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_right_panel_surface(surface, window, cx);
            }))
            .when(show_icon, |el| {
                el.child(icon_svg(surface.icon(), 13., icon_color))
            })
            .child(div().truncate().child(label))
            .when(show_note_dot, |el| {
                el.child(
                    div()
                        .flex_none()
                        .size(px(5.))
                        .rounded_full()
                        .bg(rgb(theme.accent)),
                )
            })
            .when_some(count_badge, |el, (num, col)| {
                el.child(
                    div()
                        .flex_none()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(10.))
                        .text_color(rgb(col))
                        .child(num),
                )
            })
    };

    let controls = div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .id("right-panel-maximize")
                .role(Role::Button)
                .aria_label(if is_maximized {
                    catalog_action_summary("panel.restore").unwrap_or("Restore right panel")
                } else {
                    catalog_action_summary("panel.maximize").unwrap_or("Maximize right panel")
                })
                .w(px(24.))
                .h(px(24.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .tooltip(keybind_tooltip(
                    if is_maximized { "Restore" } else { "Maximize" },
                    Some("Ctrl Alt E"),
                    theme,
                ))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_right_panel_maximize(window, cx);
                }))
                .child(icon_svg(
                    if is_maximized {
                        Icon::Restore
                    } else {
                        Icon::Maximize
                    },
                    14.,
                    if is_maximized {
                        theme.accent
                    } else {
                        theme.muted
                    },
                )),
        )
        .child(
            div()
                .id("right-panel-close")
                .role(Role::Button)
                .aria_label(catalog_action_summary("panel.toggle").unwrap_or("Close right panel"))
                .w(px(24.))
                .h(px(24.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .tooltip(keybind_tooltip("Close panel", Some("Ctrl Alt B"), theme))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.close_right_panel(window, cx);
                }))
                .child(icon_svg(Icon::Close, 14., theme.muted)),
        );

    let header = if is_maximized {
        div()
            .id("right-panel-tile-bar")
            .flex_none()
            .h(px(36.))
            .pl(px(12.))
            .pr(px(6.))
            .bg(rgb(theme.field))
            .border_b_1()
            .border_color(rgb(theme.hairline))
            .flex()
            .items_center()
            .gap(px(4.))
            .children(
                page_group
                    .iter()
                    .map(|&(idx, surf)| build_tile(idx, surf, true, 8.)),
            )
            .when(!page_group.is_empty() && !library_group.is_empty(), |row| {
                row.child(
                    div()
                        .w(px(1.))
                        .h(px(14.))
                        .mx(px(6.))
                        .bg(rgb(theme.hairline)),
                )
            })
            .children(
                library_group
                    .iter()
                    .map(|&(idx, surf)| build_tile(idx, surf, true, 8.)),
            )
            .child(div().flex_1())
            .child(controls)
    } else {
        let show_page_icons = density.show_page_icons();
        let show_lib_icons = density.show_library_icons();
        let page_px = if show_page_icons { 7. } else { 8. };
        let lib_px = if show_lib_icons { 8. } else { 6.5 };

        let page_line = div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .map(|row| {
                        if page_group.is_empty() {
                            row.child(
                                div()
                                    .pl(px(4.))
                                    .text_size(px(theme.text_ui()))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme.foreground))
                                    .child(active_surface.label()),
                            )
                        } else {
                            row.children(page_group.iter().map(|&(idx, surf)| {
                                build_tile(idx, surf, show_page_icons, page_px)
                            }))
                        }
                    }),
            )
            .child(controls);

        let library_line = div().w_full().flex().items_center().gap(px(2.)).children(
            library_group
                .iter()
                .map(|&(idx, surf)| build_tile(idx, surf, show_lib_icons, lib_px)),
        );

        div()
            .id("right-panel-tile-bar")
            .flex_none()
            .pl(px(8.))
            .pr(px(6.))
            .py(px(6.))
            .bg(rgb(theme.field))
            .border_b_1()
            .border_color(rgb(theme.hairline))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(page_line)
            .when(!library_group.is_empty(), |deck| deck.child(library_line))
    };

    let body: AnyElement = match active_surface {
        RightPanelSurface::Tab(PanelTab::About) => render_about_tab(
            shell,
            info,
            panel,
            is_maximized,
            zap_selector_input,
            extension_path_input,
            theme,
            cx,
        ),
        RightPanelSurface::Tab(PanelTab::Note) => render_note_tab(
            info,
            panel,
            is_maximized,
            effective_width,
            note_textarea,
            theme,
            cx,
        ),
        RightPanelSurface::Tab(PanelTab::Read) => render_read_tab(
            shell,
            info,
            panel,
            is_maximized,
            effective_width,
            read_filter,
            theme,
            cx,
        ),
        RightPanelSurface::Tab(PanelTab::Saved) => render_saved_tab(
            shell,
            info,
            panel,
            is_maximized,
            saved_filter,
            bookmark_folder_input,
            theme,
            cx,
        ),
        RightPanelSurface::History => {
            render_history_tab(shell, info, is_maximized, history_filter, theme, cx)
        }
        RightPanelSurface::Downloads => {
            render_downloads_tab(info, is_maximized, downloads_filter, theme, cx)
        }
        RightPanelSurface::Tab(PanelTab::Agent) => render_agent_tab(agent, agent_focus, theme, cx),
    };

    let drawer_content = div()
        .flex_1()
        .min_w_0()
        .h_full()
        .flex()
        .flex_col()
        .child(header)
        .child(body);

    let mut container = div()
        .id("browser-right-panel")
        .track_focus(&focus_handle)
        .h_full()
        .flex_none()
        .flex()
        .flex_row()
        .bg(rgb(theme.field))
        .border_l_1()
        .border_color(rgb(if is_overlay || is_maximized {
            theme.border
        } else {
            theme.hairline
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.mark_focus_in_right_panel(cx);
            }),
        );

    if is_maximized {
        container = container
            .absolute()
            .top_0()
            .right_0()
            .bottom_0()
            .w(px(effective_width))
            .occlude()
            .on_any_mouse_down(|_, _, cx| cx.stop_propagation());
    } else if is_overlay {
        container = container
            .absolute()
            .top_0()
            .right_0()
            .bottom_0()
            .w(px(effective_width))
            .shadow(theme.card_shadow())
            .occlude()
            .on_any_mouse_down(|_, _, cx| cx.stop_propagation());
    } else {
        container = container.w(px(effective_width));
    }

    container
        .when(!is_maximized, |el| {
            el.child(
                div()
                    .id("right-panel-resize-handle")
                    .w(px(4.))
                    .h_full()
                    .flex_none()
                    .cursor_col_resize()
                    .hover(|s| s.bg(rgb(theme.accent)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.begin_right_panel_resize(f32::from(event.position.x), cx);
                        }),
                    ),
            )
        })
        .child(drawer_content)
}

// ---------------------------------------------------------------------------
// 1. ABOUT SURFACE (Identity + 4x2 Action Tiles + Site / Session / System Cards)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_about_tab(
    shell: &Shell,
    info: RightPanelInfo,
    panel: &RightPanelState,
    is_maximized: bool,
    zap_selector_input: &Entity<InputState>,
    extension_path_input: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let origin = classify_origin(&info.url);
    let title = tab_display_label(&info.title, &info.url);
    let canon = canonical_url(&info.url);
    let host = host_from_url(&info.url);
    let is_internal_page = matches!(
        origin.security,
        OriginSecurity::Internal | OriginSecurity::Blank
    );
    let hover_bg = theme.hover_fill();
    let favicon = shell.favicon_for_url(&info.url).cloned();

    // Context-shaped Reader Outline card FIRST when Reader Mode is active.
    let reader_card: Option<AnyElement> = info.reader_outline.as_ref().map(|outline| {
        let headings = outline.headings.clone();
        let selected = outline.selected_heading;
        let summary_line = humanize_reader_summary(outline);
        kit::card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(kit::section_label("Outline", theme))
                    .child(kit::badge(
                        format!("{} sections", headings.len()),
                        theme.wash,
                        theme.muted,
                        theme,
                    )),
            )
            .map(|c| {
                if headings.is_empty() {
                    c.child(
                        div()
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .child("No section headings."),
                    )
                } else {
                    c.child(div().flex().flex_col().gap(px(1.)).children(
                        headings.into_iter().enumerate().map(|(idx, h)| {
                            let indent = (h.level.saturating_sub(1) as f32) * 10.0;
                            let is_sel = selected == Some(idx);
                            div()
                                .id(("toc-heading", idx))
                                .role(Role::Button)
                                .cursor_pointer()
                                .pl(px(8. + indent))
                                .pr(px(6.))
                                .py(px(4.))
                                .rounded(px(5.))
                                .when(is_sel, |el| el.bg(rgb(theme.selection)))
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if is_sel {
                                    theme.foreground
                                } else {
                                    theme.muted
                                }))
                                .hover(move |s| {
                                    s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground))
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_reader_heading(idx, cx);
                                }))
                                .truncate()
                                .child(h.text)
                        }),
                    ))
                }
            })
            .child(
                div()
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .child(summary_line),
            )
            .into_any_element()
    });

    // Identity header: 32×32 rounded-8 favicon tile + title + host · security.
    let subtitle_host = if host.is_empty() {
        origin.host.clone()
    } else {
        host.clone()
    };
    let identity = div()
        .flex()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .flex_none()
                .size(px(32.))
                .rounded(px(8.))
                .bg(rgb(theme.background))
                .border_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_center()
                .child(render_site_favicon(
                    favicon.as_ref(),
                    &info.url,
                    20.,
                    if origin.is_insecure_warning() {
                        theme.danger
                    } else {
                        theme.accent
                    },
                    info.is_private,
                )),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .max_h(px(36.))
                        .overflow_hidden()
                        .text_size(px(theme.text_title()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if origin.is_insecure_warning() {
                            theme.danger
                        } else {
                            theme.foreground
                        }))
                        .child(title),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(format!("{subtitle_host} · {}", origin.security_label())),
                ),
        );

    // 4×2 (drawer) or 8-up (Maximized) Action Tiles — zero redundant Back/Fwd/Reload!
    let action_tile =
        |id: &'static str,
         icon: Icon,
         label: &'static str,
         aria: &'static str,
         shortcut: Option<&'static str>,
         enabled: bool,
         active: bool,
         on_click: fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>)| {
            let icon_color = if !enabled {
                theme.border
            } else if active {
                theme.accent
            } else {
                theme.muted
            };
            let label_color = if !enabled {
                theme.border
            } else if active {
                theme.foreground
            } else {
                theme.secondary
            };
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(aria)
                .flex_1()
                .min_w_0()
                .h(px(42.))
                .px(px(4.))
                .rounded(px(6.))
                .bg(rgb(if active {
                    theme.selection
                } else {
                    theme.background
                }))
                .border_1()
                .border_color(rgb(if active { theme.border } else { theme.hairline }))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(3.))
                .when(enabled, |btn| {
                    btn.cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                        .tooltip(keybind_tooltip(aria, shortcut, theme))
                        .on_click(
                            cx.listener(move |this, _, window, cx| on_click(this, window, cx)),
                        )
                })
                .child(icon_svg(icon, 14., icon_color))
                .child(
                    div()
                        .truncate()
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(label_color))
                        .child(label),
                )
        };

    let tile_save = action_tile(
        "panel-save",
        if info.is_bookmarked {
            Icon::BookmarkFilled
        } else {
            Icon::Bookmark
        },
        if info.is_bookmarked { "Saved" } else { "Save" },
        if info.is_bookmarked {
            "Remove bookmark"
        } else {
            "Save bookmark"
        },
        Some("Ctrl D"),
        true,
        info.is_bookmarked,
        |this, _, cx| this.toggle_bookmark_active(cx),
    );
    let tile_pin = action_tile(
        "panel-pin",
        Icon::Pin,
        if info.is_pinned { "Unpin" } else { "Pin" },
        if info.is_pinned {
            "Unpin tab"
        } else {
            "Pin tab"
        },
        None,
        true,
        info.is_pinned,
        |this, _, cx| this.toggle_pin_active(cx),
    );
    let tile_reader = action_tile(
        "panel-reader",
        Icon::Reader,
        if info.reader_outline.is_some() {
            "Live"
        } else {
            "Reader"
        },
        if info.reader_outline.is_some() {
            "Exit Reader Mode"
        } else {
            "Reader Mode"
        },
        Some("Ctrl Alt R"),
        true,
        info.reader_outline.is_some(),
        |this, window, cx| this.toggle_reader_mode(window, cx),
    );
    let tile_copy = action_tile(
        "panel-copy-url",
        Icon::Copy,
        "Copy",
        "Copy URL",
        Some("Ctrl ⇧ C"),
        !info.url.is_empty(),
        false,
        |this, _, cx| this.copy_active_address(cx),
    );
    let tile_inspect = action_tile(
        "panel-devtools",
        Icon::Crosshair,
        "Inspect",
        if info.devtools_open {
            "Close DevTools"
        } else {
            "Inspect element"
        },
        Some("F12"),
        info.document > 0 || !is_internal_page,
        info.devtools_open,
        |this, window, cx| this.toggle_devtools(window, cx),
    );
    let tile_find = action_tile(
        "panel-find",
        Icon::Search,
        "Find",
        "Find in page",
        Some("Ctrl F"),
        true,
        false,
        |this, window, cx| this.open_find_in_page(window, cx),
    );
    let tile_source = action_tile(
        "panel-source",
        Icon::Code,
        "Source",
        "View page source",
        Some("Ctrl U"),
        info.url.starts_with("http://") || info.url.starts_with("https://"),
        false,
        |this, window, cx| this.open_active_view_source(window, cx),
    );
    let tile_pdf = action_tile(
        "panel-print-pdf",
        Icon::Printer,
        "PDF",
        "Save page as PDF",
        Some("Ctrl P"),
        info.document > 0 || !is_internal_page,
        false,
        |this, window, cx| this.print_active_page_to_pdf(window, cx),
    );

    let action_grid = if is_maximized {
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(tile_save)
            .child(tile_pin)
            .child(tile_reader)
            .child(tile_copy)
            .child(tile_inspect)
            .child(tile_find)
            .child(tile_source)
            .child(tile_pdf)
    } else {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(tile_save)
                    .child(tile_pin)
                    .child(tile_reader)
                    .child(tile_copy),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(tile_inspect)
                    .child(tile_find)
                    .child(tile_source)
                    .child(tile_pdf),
            )
    };

    // Card 1: Site (Shield + disclosures + Connection/Address + Permissions)
    let show_zapper = is_maximized || panel.about_zapper_expanded;
    let show_blocked = is_maximized || panel.about_blocked_expanded;
    let show_perms = is_maximized || panel.about_permissions_expanded;

    let site_card = {
        let mut c = kit::card(theme);
        if is_internal_page {
            c = c.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(kit::section_label("Shield", theme))
                    .child(
                        div()
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .child("Not applicable here"),
                    ),
            );
        } else {
            let mode = info.shield_mode;
            let blocked_count = info.shield_snapshot.as_ref().map_or(0, |s| s.blocked_count);
            let lowered = mode == ShieldMode::Off;
            let recent_blocks: Vec<_> = info
                .shield_snapshot
                .as_ref()
                .map(|s| {
                    let mut dedup = BTreeSet::new();
                    s.recent_blocks
                        .iter()
                        .rev()
                        .filter(|e| dedup.insert(e.host.clone()))
                        .take(12)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            c = c
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .text_size(px(theme.text_meta()))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(if lowered {
                                            theme.warning
                                        } else {
                                            theme.foreground
                                        }))
                                        .child("Shield"),
                                )
                                .child(if lowered {
                                    kit::badge("Lowered", theme.wash, theme.warning, theme)
                                } else {
                                    kit::badge(
                                        format!("{blocked_count} blocked"),
                                        theme.wash,
                                        theme.muted,
                                        theme,
                                    )
                                }),
                        )
                        .child(kit::icon_btn(
                            "shield-refresh-log",
                            Icon::Reload,
                            "Refresh Shield log",
                            None,
                            false,
                            false,
                            |this, _, cx| this.query_active_shield_log(cx),
                            theme,
                            cx,
                        )),
                )
                .child(
                    kit::segmented_track(theme)
                        .bg(rgb(theme.field))
                        .child(kit::segment_item(
                            "shield-mode-standard",
                            "Standard",
                            mode == ShieldMode::Standard,
                            true,
                            |this, window, cx| {
                                this.set_active_shield_mode(ShieldMode::Standard, window, cx)
                            },
                            theme,
                            cx,
                        ))
                        .child(kit::segment_item(
                            "shield-mode-strict",
                            "Strict",
                            mode == ShieldMode::Strict,
                            true,
                            |this, window, cx| {
                                this.set_active_shield_mode(ShieldMode::Strict, window, cx)
                            },
                            theme,
                            cx,
                        ))
                        .child(kit::segment_item(
                            "shield-mode-off",
                            "Off",
                            mode == ShieldMode::Off,
                            true,
                            |this, window, cx| {
                                this.set_active_shield_mode(ShieldMode::Off, window, cx)
                            },
                            theme,
                            cx,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(kit::disclosure_header(
                            "about-zapper-disclosure",
                            show_zapper,
                            "Zap element",
                            String::new(),
                            None,
                            |this, _, cx| {
                                this.right_panel.about_zapper_expanded =
                                    !this.right_panel.about_zapper_expanded;
                                cx.notify();
                            },
                            theme,
                            cx,
                        ))
                        .when(show_zapper, |col| {
                            col.child(
                                div()
                                    .pt(px(6.))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .h(px(26.))
                                            .px(px(6.))
                                            .rounded(px(5.))
                                            .bg(rgb(theme.field))
                                            .border_1()
                                            .border_color(rgb(theme.hairline))
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(FilterInput::new(zap_selector_input)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("shield-zap-apply")
                                            .role(Role::Button)
                                            .aria_label("Zap CSS selector")
                                            .cursor_pointer()
                                            .h(px(26.))
                                            .px(px(8.))
                                            .rounded(px(5.))
                                            .border_1()
                                            .border_color(rgb(theme.hairline))
                                            .flex()
                                            .items_center()
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(theme.foreground))
                                            .hover(move |s| s.bg(rgb(hover_bg)))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.zap_selector_on_active(window, cx);
                                            }))
                                            .child("Zap"),
                                    )
                                    .child(
                                        div()
                                            .id("shield-zap-undo")
                                            .role(Role::Button)
                                            .aria_label("Undo last Element Zapper rule")
                                            .cursor_pointer()
                                            .h(px(26.))
                                            .px(px(6.))
                                            .rounded(px(5.))
                                            .flex()
                                            .items_center()
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(theme.muted))
                                            .hover(move |s| {
                                                s.bg(rgb(hover_bg))
                                                    .text_color(rgb(theme.foreground))
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.undo_zap_on_active(window, cx);
                                            }))
                                            .child("Undo"),
                                    ),
                            )
                        }),
                )
                .when(!recent_blocks.is_empty(), |card_el| {
                    let count_str = recent_blocks.len().to_string();
                    card_el.child(
                        div()
                            .flex()
                            .flex_col()
                            .child(kit::disclosure_header(
                                "about-blocked-disclosure",
                                show_blocked,
                                "Blocked hosts",
                                count_str,
                                None,
                                |this, _, cx| {
                                    this.right_panel.about_blocked_expanded =
                                        !this.right_panel.about_blocked_expanded;
                                    cx.notify();
                                },
                                theme,
                                cx,
                            ))
                            .when(show_blocked, |col| {
                                col.child(div().pt(px(4.)).flex().flex_col().gap(px(2.)).children(
                                    recent_blocks.into_iter().enumerate().map(|(idx, entry)| {
                                        let blocked_host = entry.host.clone();
                                        let detail = if entry.resource_type.is_empty() {
                                            entry.layer.clone()
                                        } else {
                                            format!("{} · {}", entry.resource_type, entry.layer)
                                        };
                                        div()
                                            .id(("shield-blocked-row", idx))
                                            .px(px(6.))
                                            .py(px(4.))
                                            .rounded(px(5.))
                                            .hover(move |s| s.bg(rgb(hover_bg)))
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_size(px(theme.text_meta()))
                                                            .text_color(rgb(theme.foreground))
                                                            .child(blocked_host.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_size(px(10.))
                                                            .text_color(rgb(theme.muted))
                                                            .child(detail),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id(("shield-allow-host", idx))
                                                    .role(Role::Button)
                                                    .aria_label(format!(
                                                        "Allow {blocked_host} on this site"
                                                    ))
                                                    .flex_none()
                                                    .cursor_pointer()
                                                    .px(px(6.))
                                                    .py(px(2.))
                                                    .rounded(px(4.))
                                                    .text_size(px(10.))
                                                    .text_color(rgb(theme.accent))
                                                    .hover(move |s| s.bg(rgb(hover_bg)))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.allow_shield_host_on_active(
                                                                blocked_host.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child("Allow"),
                                            )
                                    }),
                                ))
                            }),
                    )
                });
        }

        let perms = info.site_permissions.clone();
        c.child(div().h(px(1.)).bg(rgb(theme.hairline)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(kit::kv_row("Connection", origin.security_label(), theme))
                    .child(kit::kv_row(
                        "Address",
                        if canon.is_empty() {
                            "Uncommitted".to_owned()
                        } else {
                            strip_url_scheme(&canon)
                        },
                        theme,
                    )),
            )
            .when(!perms.is_empty(), |card_el| {
                let count_label = format!("{} set", perms.len());
                card_el.child(
                    div()
                        .flex()
                        .flex_col()
                        .child(kit::disclosure_header(
                            "about-perms-disclosure",
                            show_perms,
                            "Permissions",
                            count_label,
                            None,
                            |this, _, cx| {
                                this.right_panel.about_permissions_expanded =
                                    !this.right_panel.about_permissions_expanded;
                                cx.notify();
                            },
                            theme,
                            cx,
                        ))
                        .when(show_perms, |col| {
                            col.child(div().pt(px(4.)).flex().flex_col().gap(px(4.)).children(
                                perms.into_iter().enumerate().map(|(idx, rec)| {
                                    let allowed = rec.decision == SitePermissionDecision::Allow;
                                    let pid = rec.profile_id.clone();
                                    let orig = rec.origin.clone();
                                    let perm = rec.permission.clone();
                                    let pid_rev = pid.clone();
                                    let orig_rev = orig.clone();
                                    let perm_rev = perm.clone();
                                    let next_decision = if allowed {
                                        SitePermissionDecision::Deny
                                    } else {
                                        SitePermissionDecision::Allow
                                    };
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(5.))
                                                .child(icon_svg(
                                                    permission_icon(&perm),
                                                    12.,
                                                    if allowed {
                                                        theme.accent
                                                    } else {
                                                        theme.danger
                                                    },
                                                ))
                                                .child(
                                                    div()
                                                        .text_size(px(theme.text_meta()))
                                                        .text_color(rgb(theme.foreground))
                                                        .child(permission_display_label(&perm)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(4.))
                                                .child(
                                                    div()
                                                        .id(("about-perm-toggle", idx))
                                                        .role(Role::Button)
                                                        .px(px(6.))
                                                        .py(px(1.))
                                                        .rounded(px(4.))
                                                        .border_1()
                                                        .border_color(rgb(theme.hairline))
                                                        .cursor_pointer()
                                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                                        .text_size(px(10.))
                                                        .text_color(rgb(if allowed {
                                                            theme.accent
                                                        } else {
                                                            theme.danger
                                                        }))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.update_saved_site_permission(
                                                                    &pid,
                                                                    &orig,
                                                                    &perm,
                                                                    next_decision,
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(if allowed {
                                                            "Allowed"
                                                        } else {
                                                            "Blocked"
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .id(("about-perm-reset", idx))
                                                        .role(Role::Button)
                                                        .px(px(4.))
                                                        .py(px(1.))
                                                        .rounded(px(4.))
                                                        .cursor_pointer()
                                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                                        .text_size(px(10.))
                                                        .text_color(rgb(theme.muted))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.revoke_saved_site_permission(
                                                                    &pid_rev, &orig_rev, &perm_rev,
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child("Reset"),
                                                ),
                                        )
                                }),
                            ))
                        }),
                )
            })
    };

    // Card 2: Session (Workspace · Profile chips · Vault + Autofill · Shortcuts)
    let session_card = {
        let profile_value: AnyElement = if info.is_private || info.profiles.is_empty() {
            div()
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.foreground))
                .child(if info.is_private {
                    format!("{} (Private)", info.profile)
                } else {
                    info.profile.clone()
                })
                .into_any_element()
        } else {
            let assigned = info.workspace_assigned_profile_id;
            let is_named_ws = info.active_workspace_is_named;
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .children(info.profiles.iter().enumerate().map(|(idx, prof)| {
                    let is_selected = if prof.is_default {
                        assigned.is_none() || assigned == Some(prof.id)
                    } else {
                        assigned == Some(prof.id)
                    };
                    let target_pid = if prof.is_default { None } else { Some(prof.id) };
                    let pname = prof.name.clone();
                    div()
                        .id(("about-profile-chip", idx))
                        .role(Role::Button)
                        .h(px(20.))
                        .px(px(7.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(if is_selected {
                            rgba(0x00000000)
                        } else {
                            rgb(theme.hairline)
                        })
                        .when(is_selected, |el| el.bg(rgb(theme.selection)))
                        .flex()
                        .items_center()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(if is_selected {
                            theme.foreground
                        } else {
                            theme.muted
                        }))
                        .when(is_named_ws, |el| {
                            el.cursor_pointer()
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.assign_active_workspace_profile(target_pid, window, cx);
                                }))
                        })
                        .child(pname)
                }))
                .child(
                    div()
                        .id("about-create-profile-work")
                        .role(Role::Button)
                        .h(px(20.))
                        .px(px(6.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                        .text_size(px(10.5))
                        .text_color(rgb(theme.muted))
                        .tooltip(keybind_tooltip(
                            "Create an isolated cookie/login profile",
                            None,
                            theme,
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.quick_create_isolated_profile(window, cx);
                        }))
                        .child("+ New"),
                )
                .into_any_element()
        };

        let vault_value: AnyElement = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.foreground))
                    .child(info.vault_backend_label.clone()),
            )
            .child(
                div()
                    .id("about-vault-autofill")
                    .role(Role::Button)
                    .aria_label("Open Vault Autofill picker")
                    .flex_none()
                    .cursor_pointer()
                    .h(px(20.))
                    .px(px(7.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(rgb(theme.hairline))
                    .flex()
                    .items_center()
                    .hover(move |s| s.bg(rgb(hover_bg)))
                    .tooltip(keybind_tooltip("Vault autofill", Some("Ctrl ⇧ \\"), theme))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme.accent))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_vault_picker(window, cx);
                    }))
                    .child("Autofill"),
            )
            .into_any_element();

        let routing_value = {
            let has_host = !host_from_url(&info.url).is_empty()
                && (info.url.starts_with("http://") || info.url.starts_with("https://"));
            let has_rule = info.site_routing_rule.is_some();
            let rule_label = info
                .site_routing_rule
                .clone()
                .unwrap_or_else(|| "Default routing".to_owned());
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(if has_rule {
                            theme.accent
                        } else {
                            theme.foreground
                        }))
                        .child(rule_label),
                )
                .when(has_host, |row| {
                    row.child(
                        div()
                            .id("about-site-route-toggle")
                            .role(Role::Button)
                            .cursor_pointer()
                            .flex_none()
                            .h(px(20.))
                            .px(px(6.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .flex()
                            .items_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.accent))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_site_routing_rule_for_active(window, cx);
                            }))
                            .child(if has_rule { "Clear" } else { "Always here" }),
                    )
                })
                .into_any_element()
        };

        kit::card(theme)
            .gap(px(2.))
            .child(kit::kv_row("Workspace", info.workspace.clone(), theme))
            .child(kit::kv_row_custom("Profile", profile_value, theme))
            .child(kit::kv_row_custom("Vault", vault_value, theme))
            .child(kit::kv_row_custom("Routing", routing_value, theme))
            .child(kit::kv_row(
                "Shortcuts",
                info.site_passthrough_summary.clone(),
                theme,
            ))
    };

    // Card 3: System (Memory · Extensions · Sync · Engine collapsible disclosures)
    let show_memory = is_maximized || panel.about_memory_expanded;
    let show_extensions = is_maximized || panel.about_extensions_expanded;
    let show_sync = is_maximized || panel.about_sync_expanded;
    let show_engine = is_maximized || panel.engine_diagnostics_expanded;

    let system_card = {
        let mem = &info.memory_status;
        let tc = mem.tier_counts;
        let (p_code, p_color) = match mem.pressure_level {
            PressureLevel::Normal => ("P0", None),
            PressureLevel::Elevated => ("P1", Some(theme.warning)),
            PressureLevel::High => ("P2", Some(theme.warning)),
            PressureLevel::Critical => ("P3", Some(theme.danger)),
        };
        let mem_summary = if let Some(ref hr) = mem.headroom {
            let avail_gib = bytes_to_mib(hr.effective_available_bytes) as f64 / 1024.0;
            format!("{p_code} · {avail_gib:.1} GiB free")
        } else {
            format!("{p_code} · {} MiB budget", mem.budget_mb)
        };
        let headroom_detail = if let Some(ref hr) = mem.headroom {
            let avail_gib = bytes_to_mib(hr.effective_available_bytes) as f64 / 1024.0;
            let avail_pct = (hr.effective_available_ratio * 100.0).round() as u32;
            format!(
                "{avail_gib:.1} GiB free ({avail_pct}%) · PSI {:.1}%",
                hr.psi_some_avg10
            )
        } else {
            format!(
                "Budget {} MiB · max {} live",
                mem.budget_mb, mem.max_active_renderers
            )
        };
        let active_cnt = tc.t0_focused + tc.t1_visible_unfocused;
        let tier_summary = format!(
            "{active_cnt} active · {} hidden · {} frozen · {} cold",
            tc.t2_hidden,
            tc.t3_frozen,
            tc.t4_hibernated + tc.t5_cold
        );
        let active_explain = info
            .active_tab_memory
            .as_ref()
            .map(|exp| exp.summary.clone())
            .unwrap_or_else(|| "Active tab live in foreground".to_owned());
        let cur_preset = mem.policy_preset;

        let exts = info.extensions.clone();
        let enabled_exts = exts.items.iter().filter(|e| e.enabled).count();
        let ext_summary = if exts.is_private {
            "Disabled (Private)".to_owned()
        } else if exts.restart_required {
            "Restart to apply".to_owned()
        } else {
            format!(
                "{enabled_exts} on · {}/{} pinned",
                exts.pinned_count, exts.max_pinned
            )
        };
        let ext_summary_color = if exts.restart_required && !exts.is_private {
            Some(theme.accent)
        } else if exts.passkey_conflict.is_some() {
            Some(theme.warning)
        } else {
            None
        };

        let mut engine_rows: Vec<(&'static str, String)> = vec![
            ("Pipeline", info.frame_info.clone()),
            ("Document", info.document.to_string()),
            ("Open tabs", info.tab_count.to_string()),
        ];
        if let Some(geom) = info.geometry {
            let b = geom.snapped;
            engine_rows.push((
                "Viewport",
                format!(
                    "{:.0}×{:.0} @ {}× (rev {})",
                    b.width, b.height, geom.scale, geom.revision
                ),
            ));
        }
        if let Some(p) = info.popup {
            engine_rows.push((
                "Popup",
                format!(
                    "{},{} {}×{}",
                    p.drawn_rect.x, p.drawn_rect.y, p.drawn_rect.width, p.drawn_rect.height
                ),
            ));
        }
        engine_rows.push(("Cursor", format!("{:?}", info.cursor)));
        engine_rows.push((
            "Capture",
            if info.captured { "Active" } else { "Idle" }.into(),
        ));

        kit::card(theme)
            .gap(px(4.))
            // 1. Memory disclosure
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(kit::disclosure_header(
                        "about-memory-disclosure",
                        show_memory,
                        "Memory",
                        mem_summary,
                        p_color,
                        |this, _, cx| {
                            this.right_panel.about_memory_expanded =
                                !this.right_panel.about_memory_expanded;
                            cx.notify();
                        },
                        theme,
                        cx,
                    ))
                    .when(show_memory, |col| {
                        col.child(
                            div()
                                .pt(px(8.))
                                .pb(px(4.))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(
                                    kit::segmented_track(theme)
                                        .bg(rgb(theme.field))
                                        .child(kit::segment_item(
                                            "about-mem-light",
                                            "Light",
                                            cur_preset == MemoryPreset::Light,
                                            true,
                                            |this, _, cx| {
                                                this.set_memory_preset(MemoryPreset::Light, cx)
                                            },
                                            theme,
                                            cx,
                                        ))
                                        .child(kit::segment_item(
                                            "about-mem-balanced",
                                            "Balanced",
                                            cur_preset == MemoryPreset::Balanced,
                                            true,
                                            |this, _, cx| {
                                                this.set_memory_preset(MemoryPreset::Balanced, cx)
                                            },
                                            theme,
                                            cx,
                                        ))
                                        .child(kit::segment_item(
                                            "about-mem-perf",
                                            "Performance",
                                            cur_preset == MemoryPreset::Performance,
                                            true,
                                            |this, _, cx| {
                                                this.set_memory_preset(
                                                    MemoryPreset::Performance,
                                                    cx,
                                                )
                                            },
                                            theme,
                                            cx,
                                        )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .truncate()
                                                .font_family(theme.font_mono.clone())
                                                .text_size(px(10.5))
                                                .text_color(rgb(theme.foreground))
                                                .child(headroom_detail),
                                        )
                                        .child(
                                            div()
                                                .id("about-memory-freeze-idle")
                                                .role(Role::Button)
                                                .flex_none()
                                                .cursor_pointer()
                                                .h(px(20.))
                                                .px(px(7.))
                                                .rounded(px(4.))
                                                .border_1()
                                                .border_color(rgb(theme.hairline))
                                                .flex()
                                                .items_center()
                                                .hover(move |s| {
                                                    s.bg(rgb(hover_bg))
                                                        .text_color(rgb(theme.foreground))
                                                })
                                                .tooltip(keybind_tooltip(
                                                    "Freeze unprotected background tabs",
                                                    None,
                                                    theme,
                                                ))
                                                .text_size(px(10.))
                                                .text_color(rgb(theme.muted))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.freeze_idle_tabs_now(window, cx);
                                                }))
                                                .child("Freeze idle"),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme.muted))
                                        .child(tier_summary),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(rgb(theme.muted))
                                        .child(active_explain),
                                ),
                        )
                    }),
            )
            .child(div().h(px(1.)).bg(rgb(theme.hairline)))
            // 2. Extensions disclosure
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(kit::disclosure_header(
                        "about-extensions-disclosure",
                        show_extensions,
                        "Extensions",
                        ext_summary,
                        ext_summary_color,
                        |this, _, cx| {
                            this.right_panel.about_extensions_expanded =
                                !this.right_panel.about_extensions_expanded;
                            cx.notify();
                        },
                        theme,
                        cx,
                    ))
                    .when(show_extensions, |col| {
                        col.child(
                            div()
                                .pt(px(8.))
                                .pb(px(4.))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .when(exts.is_private, |inner| {
                                    inner.child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(theme.muted))
                                            .child("Extensions are unconditionally disabled in Private workspaces."),
                                    )
                                })
                                .when_some(exts.passkey_conflict.clone(), |inner, conflict| {
                                    inner.child(
                                        div()
                                            .px(px(8.))
                                            .py(px(5.))
                                            .rounded(px(5.))
                                            .bg(rgb(theme.wash))
                                            .border_1()
                                            .border_color(rgb(theme.warning))
                                            .text_size(px(10.5))
                                            .text_color(rgb(theme.warning))
                                            .child(format!("Passkey conflict: {conflict}")),
                                    )
                                })
                                .when(!exts.is_private, |inner| {
                                    inner.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .h(px(26.))
                                                    .px(px(6.))
                                                    .rounded(px(5.))
                                                    .bg(rgb(theme.field))
                                                    .border_1()
                                                    .border_color(rgb(theme.hairline))
                                                    .flex()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .child(FilterInput::new(
                                                                extension_path_input,
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("about-ext-install")
                                                    .role(Role::Button)
                                                    .aria_label("Install extension from path")
                                                    .cursor_pointer()
                                                    .h(px(26.))
                                                    .px(px(8.))
                                                    .rounded(px(5.))
                                                    .border_1()
                                                    .border_color(rgb(theme.hairline))
                                                    .flex()
                                                    .items_center()
                                                    .hover(move |s| s.bg(rgb(hover_bg)))
                                                    .text_size(px(theme.text_meta()))
                                                    .text_color(rgb(theme.foreground))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.install_extension_from_input(
                                                            window, cx,
                                                        );
                                                    }))
                                                    .child("Load"),
                                            )
                                            .when(exts.restart_required, |row| {
                                                row.child(
                                                    div()
                                                        .id("about-ext-restart")
                                                        .role(Role::Button)
                                                        .cursor_pointer()
                                                        .h(px(26.))
                                                        .px(px(8.))
                                                        .rounded(px(5.))
                                                        .bg(rgb(theme.accent))
                                                        .flex()
                                                        .items_center()
                                                        .text_size(px(theme.text_meta()))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(theme.background))
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.restart_engine_for_extensions(
                                                                    window, cx,
                                                                );
                                                            },
                                                        ))
                                                        .child("Apply"),
                                                )
                                            }),
                                    )
                                })
                                .when_some(exts.last_error.clone(), |inner, err| {
                                    inner.child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(theme.danger))
                                            .child(err),
                                    )
                                })
                                .when(exts.native_hosts_projected > 0, |inner| {
                                    inner.child(
                                        div()
                                            .text_size(px(10.))
                                            .text_color(rgb(theme.muted))
                                            .child(format!(
                                                "{} native messaging host(s) projected",
                                                exts.native_hosts_projected
                                            )),
                                    )
                                })
                                .when(!exts.is_private && !exts.items.is_empty(), |inner| {
                                    inner.children(exts.items.into_iter().enumerate().map(
                                        |(idx, ext)| {
                                            let id_en = ext.id.clone();
                                            let id_pin = ext.id.clone();
                                            let id_acc = ext.id.clone();
                                            let id_rm = ext.id.clone();
                                            div()
                                                .id(("about-ext-row", idx))
                                                .px(px(7.))
                                                .py(px(6.))
                                                .rounded(px(6.))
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
                                                                .text_size(px(theme.text_meta()))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(rgb(if ext.enabled {
                                                                    theme.foreground
                                                                } else {
                                                                    theme.muted
                                                                }))
                                                                .child(format!(
                                                                    "{} · v{}",
                                                                    ext.name, ext.version
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .id(("about-ext-toggle", idx))
                                                                .role(Role::Button)
                                                                .cursor_pointer()
                                                                .px(px(6.))
                                                                .py(px(1.))
                                                                .rounded(px(4.))
                                                                .border_1()
                                                                .border_color(rgb(theme.hairline))
                                                                .hover(move |s| {
                                                                    s.bg(rgb(hover_bg))
                                                                })
                                                                .text_size(px(10.))
                                                                .text_color(rgb(if ext.enabled {
                                                                    theme.accent
                                                                } else {
                                                                    theme.muted
                                                                }))
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.toggle_extension_enabled(
                                                                            &id_en, cx,
                                                                        );
                                                                    },
                                                                ))
                                                                .child(if ext.enabled {
                                                                    "On"
                                                                } else {
                                                                    "Off"
                                                                }),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap(px(4.))
                                                        .child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap(px(4.))
                                                                .child(
                                                                    div()
                                                                        .id(("about-ext-pin", idx))
                                                                        .role(Role::Button)
                                                                        .cursor_pointer()
                                                                        .px(px(6.))
                                                                        .py(px(1.))
                                                                        .rounded(px(4.))
                                                                        .border_1()
                                                                        .border_color(rgb(
                                                                            if ext.pinned {
                                                                                theme.accent
                                                                            } else {
                                                                                theme.hairline
                                                                            },
                                                                        ))
                                                                        .hover(move |s| {
                                                                            s.bg(rgb(hover_bg))
                                                                        })
                                                                        .text_size(px(10.))
                                                                        .text_color(rgb(
                                                                            if ext.pinned {
                                                                                theme.accent
                                                                            } else {
                                                                                theme.muted
                                                                            },
                                                                        ))
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                this.toggle_extension_pinned(
                                                                                    &id_pin, cx,
                                                                                );
                                                                            },
                                                                        ))
                                                                        .child(if ext.pinned {
                                                                            "Pinned"
                                                                        } else {
                                                                            "Pin"
                                                                        }),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .id(("about-ext-site", idx))
                                                                        .role(Role::Button)
                                                                        .cursor_pointer()
                                                                        .px(px(6.))
                                                                        .py(px(1.))
                                                                        .rounded(px(4.))
                                                                        .border_1()
                                                                        .border_color(rgb(
                                                                            theme.hairline,
                                                                        ))
                                                                        .hover(move |s| {
                                                                            s.bg(rgb(hover_bg))
                                                                        })
                                                                        .text_size(px(10.))
                                                                        .text_color(rgb(
                                                                            theme.muted,
                                                                        ))
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                this.cycle_extension_site_access(
                                                                                    &id_acc, cx,
                                                                                );
                                                                            },
                                                                        ))
                                                                        .child(site_access_label(
                                                                            ext.site_access,
                                                                        )),
                                                                ),
                                                        )
                                                        .child(kit::icon_btn(
                                                            ("about-ext-remove", idx),
                                                            Icon::Trash,
                                                            "Remove extension",
                                                            None,
                                                            true,
                                                            false,
                                                            move |this, _, cx| {
                                                                this.remove_extension(&id_rm, cx);
                                                            },
                                                            theme,
                                                            cx,
                                                        )),
                                                )
                                        },
                                    ))
                                }),
                        )
                    }),
            )
            .child(div().h(px(1.)).bg(rgb(theme.hairline)))
            // 3. Sync disclosure (HLC CRDT local-first multi-device sync)
            .child({
                let sync_info = info.sync.clone();
                let sync_summary = format!(
                    "{} · {} ops",
                    if sync_info.mode_active {
                        "Active"
                    } else {
                        "Local"
                    },
                    sync_info.local_seq
                );
                let sync_badge_color = if sync_info.last_error.is_some() {
                    Some(theme.danger)
                } else if sync_info.mode_active {
                    Some(theme.accent)
                } else {
                    None
                };
                div()
                    .flex()
                    .flex_col()
                    .child(kit::disclosure_header(
                        "about-sync-disclosure",
                        show_sync,
                        "Sync",
                        sync_summary,
                        sync_badge_color,
                        |this, _, cx| {
                            this.right_panel.about_sync_expanded =
                                !this.right_panel.about_sync_expanded;
                            cx.notify();
                        },
                        theme,
                        cx,
                    ))
                    .when(show_sync, |col| {
                        col.child(
                            div()
                                .pt(px(6.))
                                .pb(px(4.))
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(theme.text_meta()))
                                                .text_color(rgb(theme.foreground))
                                                .child(sync_info.mode_label.clone()),
                                        )
                                        .child(
                                            div()
                                                .id("about-sync-now")
                                                .role(Role::Button)
                                                .cursor_pointer()
                                                .flex_none()
                                                .h(px(22.))
                                                .px(px(8.))
                                                .rounded(px(5.))
                                                .border_1()
                                                .border_color(rgb(theme.border))
                                                .bg(rgb(theme.field))
                                                .hover(move |s| s.bg(rgb(hover_bg)))
                                                .flex()
                                                .items_center()
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.accent))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.sync_now_live(window, cx);
                                                }))
                                                .child("Sync now"),
                                        ),
                                )
                                .child(kit::kv_row("Device", sync_info.device_name.clone(), theme))
                                .child(kit::kv_row(
                                    "CRDT state",
                                    format!(
                                        "{} ops · {} live · {} tombstones",
                                        sync_info.local_seq,
                                        sync_info.live_entities,
                                        sync_info.retained_tombstones
                                    ),
                                    theme,
                                ))
                                .when_some(sync_info.last_summary.clone(), |c, summary| {
                                    c.child(kit::kv_row("Last sync", summary, theme))
                                })
                                .when_some(sync_info.last_error.clone(), |c, err| {
                                    c.child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(rgb(theme.danger))
                                            .child(err),
                                    )
                                }),
                        )
                    })
            })
            .child(div().h(px(1.)).bg(rgb(theme.hairline)))
            // 4. Engine disclosure
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(kit::disclosure_header(
                        "about-engine-disclosure",
                        show_engine,
                        "Engine",
                        info.frame_info.clone(),
                        None,
                        |this, _, cx| this.toggle_about_engine_diagnostics(cx),
                        theme,
                        cx,
                    ))
                    .when(show_engine, |col| {
                        col.child(
                            div().pt(px(4.)).flex().flex_col().children(
                                engine_rows
                                    .into_iter()
                                    .map(|(k, v)| kit::kv_row(k, v, theme)),
                            ),
                        )
                    }),
            )
    };

    if is_maximized {
        div()
            .id("right-panel-about-wide")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(24.))
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(1040.))
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .child(identity)
                    .child(action_grid)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(24.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(12.))
                                    .when_some(reader_card, |col, card| col.child(card))
                                    .child(site_card)
                                    .child(session_card),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(12.))
                                    .child(system_card),
                            ),
                    ),
            )
            .into_any_element()
    } else {
        div()
            .id("right-panel-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .pl(px(12.))
            .pr(px(16.))
            .py(px(12.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .when_some(reader_card, |col, card| col.child(card))
            .child(identity)
            .child(action_grid)
            .child(site_card)
            .child(session_card)
            .child(system_card)
            .into_any_element()
    }
}

// ---------------------------------------------------------------------------
// 2. NOTE SURFACE (Clean Toolbar + Borderless Editor + Conditional Footer)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_note_tab(
    info: RightPanelInfo,
    panel: &RightPanelState,
    is_maximized: bool,
    effective_width: f32,
    note_textarea: &Entity<TextareaState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let scope = panel.note_scope;
    let has_valid_key = panel.note_current_key.is_some();
    let word_count = info.note_text.split_whitespace().count();
    let path_label = panel
        .note_current_path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .unwrap_or_default();
    let hover_bg = theme.hover_fill();
    let compact_editor_btn = !is_maximized && effective_width < 300.0;

    let toolbar = div()
        .flex_none()
        .h(px(40.))
        .pl(px(12.))
        .pr(px(16.))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(
            kit::segmented_track(theme)
                .child(kit::segment_item(
                    "note-scope-page",
                    "Page",
                    scope == NoteScope::Page,
                    false,
                    |this, window, cx| this.set_note_scope(NoteScope::Page, window, cx),
                    theme,
                    cx,
                ))
                .child(kit::segment_item(
                    "note-scope-workspace",
                    "Workspace",
                    scope == NoteScope::Workspace,
                    false,
                    |this, window, cx| this.set_note_scope(NoteScope::Workspace, window, cx),
                    theme,
                    cx,
                )),
        )
        .when(has_valid_key, |bar| {
            bar.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(kit::icon_btn(
                        "note-reload-btn",
                        Icon::Reload,
                        "Reload from disk",
                        None,
                        false,
                        false,
                        |this, window, cx| this.reload_active_note_from_disk(window, cx),
                        theme,
                        cx,
                    ))
                    .child(
                        div()
                            .id("note-open-editor")
                            .role(Role::Button)
                            .aria_label("Open in $EDITOR")
                            .cursor_pointer()
                            .h(px(24.))
                            .px(px(if compact_editor_btn { 6. } else { 8. }))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .font_family(theme.font_mono.clone())
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                            .tooltip(keybind_tooltip("Open in $EDITOR", None, theme))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_active_note_in_editor(cx);
                            }))
                            .when(!compact_editor_btn, |el| el.child("$EDITOR"))
                            .child(icon_svg(Icon::ExternalLink, 11., theme.muted)),
                    ),
            )
        });

    let private_consent_banner: Option<AnyElement> =
        panel.note_pending_private_consent.then(|| {
            kit::card(theme)
                .id("note-private-consent-banner")
                .flex_none()
                .mx(px(12.))
                .mt(px(8.))
                .border_l_2()
                .border_color(rgb(theme.warning))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.warning))
                        .child("Private window · Confirm disk write"),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(
                            "Writing a note from a Private window saves plain Markdown to disk.",
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("note-private-confirm")
                                .role(Role::Button)
                                .cursor_pointer()
                                .h(px(24.))
                                .px(px(9.))
                                .rounded(px(5.))
                                .border_1()
                                .border_color(rgb(theme.warning))
                                .flex()
                                .items_center()
                                .text_color(rgb(theme.warning))
                                .font_weight(FontWeight::MEDIUM)
                                .text_size(px(theme.text_meta()))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_active_note(true, cx);
                                }))
                                .child("Save to disk"),
                        )
                        .child(kit::empty_ghost_btn(
                            "note-private-cancel",
                            "Keep unsaved",
                            |this, _, cx| this.dismiss_note_private_consent(cx),
                            theme,
                            cx,
                        )),
                )
                .into_any_element()
        });

    let editor_area: AnyElement = if !has_valid_key {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .child(kit::empty_state(
                Icon::Note,
                "No page note here",
                "Page notes attach to web URLs or pinned tabs.",
                Some(kit::empty_primary_btn(
                    "note-switch-ws",
                    "Use workspace note",
                    |this, window, cx| this.set_note_scope(NoteScope::Workspace, window, cx),
                    theme,
                    cx,
                )),
                Some(kit::empty_ghost_btn(
                    "note-pin-tab",
                    "Pin this tab",
                    |this, window, cx| {
                        this.toggle_pin_active(cx);
                        this.sync_note_editor_for_active_tab(window, cx);
                    },
                    theme,
                    cx,
                )),
                theme,
            ))
            .into_any_element()
    } else if is_maximized {
        let cached_doc = panel
            .note_preview_cache
            .as_ref()
            .filter(|(cached_text, _)| cached_text == &info.note_text)
            .map(|(_, ast)| Arc::clone(ast))
            .unwrap_or_else(|| {
                Arc::new(
                    parse_markdown_to_extract_result(&info.note_text, &path_label, Some(&info.url))
                        .document,
                )
            });
        let preview_blocks =
            render_document_ast_blocks(&cached_doc, theme.size.max(14.0), None, theme);

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_row()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .p(px(24.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(640.))
                            .h_full()
                            .font_family(theme.font_mono.clone())
                            .text_size(px(theme.text_ui()))
                            .line_height(gpui::relative(1.55))
                            .child(Textarea::new(note_textarea)),
                    ),
            )
            .child(div().w(px(1.)).h_full().bg(rgb(theme.hairline)))
            .child(
                div()
                    .id("note-markdown-preview")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scroll()
                    .p(px(24.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(612.))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .children(preview_blocks),
                    ),
            )
            .into_any_element()
    } else {
        div()
            .flex_1()
            .min_h_0()
            .px(px(16.))
            .py(px(12.))
            .font_family(theme.font_mono.clone())
            .text_size(px(theme.text_ui()))
            .line_height(gpui::relative(1.55))
            .child(Textarea::new(note_textarea))
            .into_any_element()
    };

    let footer: Option<AnyElement> = has_valid_key.then(|| {
        div()
            .flex_none()
            .h(px(26.))
            .pl(px(12.))
            .pr(px(16.))
            .border_t_1()
            .border_color(rgb(theme.hairline))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .font_family(theme.font_mono.clone())
            .text_size(px(theme.text_meta()))
            .text_color(rgb(theme.muted))
            .child(div().truncate().child(path_label))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(format!("{word_count} w"))
                    .map(|row| {
                        if panel.note_dirty {
                            row.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .child(div().size(px(5.)).rounded_full().bg(rgb(theme.warning)))
                                    .child(
                                        div()
                                            .id("note-save-btn")
                                            .role(Role::Button)
                                            .aria_label("Save note")
                                            .cursor_pointer()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(px(4.))
                                            .text_color(rgb(theme.accent))
                                            .font_weight(FontWeight::MEDIUM)
                                            .hover(move |s| s.bg(rgb(hover_bg)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_active_note(false, cx);
                                            }))
                                            .child("Save"),
                                    ),
                            )
                        } else {
                            row.child("Saved")
                        }
                    }),
            )
            .into_any_element()
    });

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(toolbar)
        .when_some(private_consent_banner, |col, b| col.child(b))
        .child(editor_area)
        .when_some(footer, |col, f| col.child(f))
        .into_any_element()
}

// ---------------------------------------------------------------------------
// 3. READ SURFACE (Search + Save Page + Filter Chips + Unread Dot Rows)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_read_tab(
    shell: &Shell,
    info: RightPanelInfo,
    panel: &RightPanelState,
    is_maximized: bool,
    effective_width: f32,
    read_filter: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let filter = panel.read_status_filter;
    let query_lower = info.read_query.trim().to_ascii_lowercase();
    let total_count = info.reading_items.len();
    let unread_count = info
        .reading_items
        .iter()
        .filter(|i| i.status == ReadingStatus::Unread)
        .count();
    let items: Vec<ReadingItemRecord> = info
        .reading_items
        .into_iter()
        .filter(|item| {
            let status_ok = filter.is_none() || filter == Some(item.status);
            let query_ok = query_lower.is_empty()
                || item.title.to_ascii_lowercase().contains(&query_lower)
                || item.site.to_ascii_lowercase().contains(&query_lower)
                || item.url.to_ascii_lowercase().contains(&query_lower);
            status_ok && query_ok
        })
        .collect();
    let hover_bg = theme.hover_fill();
    let compact_save = !is_maximized && effective_width < 300.0;

    let unread_label = if unread_count > 0 {
        format!("Unread {unread_count}")
    } else {
        "Unread".to_owned()
    };

    let header = div()
        .flex_none()
        .pl(px(12.))
        .pr(px(16.))
        .py(px(10.))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(kit::search_field(read_filter, false, theme))
                .child(
                    div()
                        .id("read-save-current")
                        .role(Role::Button)
                        .aria_label("Save page to Reading List")
                        .flex_none()
                        .cursor_pointer()
                        .h(px(28.))
                        .px(px(if compact_save { 7. } else { 9. }))
                        .rounded(px(6.))
                        .bg(rgb(theme.background))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.foreground))
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .tooltip(keybind_tooltip(
                            "Save to Reading List",
                            Some("Ctrl Alt D"),
                            theme,
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_active_to_reading_list(false, window, cx);
                        }))
                        .child(icon_svg(Icon::Plus, 12., theme.accent))
                        .when(!compact_save, |el| el.child("Save page")),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .child(kit::filter_chip(
                    "read-filter-all",
                    "All",
                    filter.is_none(),
                    None,
                    false,
                    |this, _, cx| this.set_read_status_filter(None, cx),
                    theme,
                    cx,
                ))
                .child(kit::filter_chip(
                    "read-filter-unread",
                    unread_label,
                    filter == Some(ReadingStatus::Unread),
                    None,
                    false,
                    |this, _, cx| this.set_read_status_filter(Some(ReadingStatus::Unread), cx),
                    theme,
                    cx,
                ))
                .child(kit::filter_chip(
                    "read-filter-reading",
                    "Reading",
                    filter == Some(ReadingStatus::Reading),
                    None,
                    false,
                    |this, _, cx| this.set_read_status_filter(Some(ReadingStatus::Reading), cx),
                    theme,
                    cx,
                ))
                .child(kit::filter_chip(
                    "read-filter-archived",
                    "Archived",
                    filter == Some(ReadingStatus::Archived),
                    None,
                    false,
                    |this, _, cx| this.set_read_status_filter(Some(ReadingStatus::Archived), cx),
                    theme,
                    cx,
                )),
        );

    let list_body = div()
        .id("read-panel-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .pl(px(if is_maximized { 24. } else { 8. }))
        .pr(px(if is_maximized { 24. } else { 12. }))
        .py(px(if is_maximized { 20. } else { 8. }))
        .flex()
        .flex_col()
        .when(is_maximized, |el| el.items_center())
        .child(
            div()
                .w_full()
                .when(is_maximized, |inner| {
                    inner
                        .max_w(px(1100.))
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.))
                })
                .when(!is_maximized, |inner| inner.flex().flex_col().gap(px(2.)))
                .map(|el| {
                    if items.is_empty() {
                        if total_count == 0 {
                            el.child(kit::empty_state(
                                Icon::Reader,
                                "Nothing to read yet",
                                "Save a page as offline Markdown.",
                                Some(kit::empty_primary_btn(
                                    "read-empty-save",
                                    "Save this page",
                                    |this, window, cx| {
                                        this.save_active_to_reading_list(false, window, cx);
                                    },
                                    theme,
                                    cx,
                                )),
                                None,
                                theme,
                            ))
                        } else {
                            el.child(kit::empty_state(
                                Icon::Reader,
                                "No matching articles",
                                "Try clearing your filter or search query.",
                                None,
                                Some(kit::empty_ghost_btn(
                                    "read-empty-show-all",
                                    "Show all",
                                    |this, window, cx| {
                                        this.clear_read_filters(window, cx);
                                    },
                                    theme,
                                    cx,
                                )),
                                theme,
                            ))
                        }
                    } else {
                        el.children(items.into_iter().enumerate().map(|(idx, item)| {
                            let read_min =
                                ((item.word_count as f32) / 220.0).ceil().max(1.0) as u32;
                            let item_id = item.id;
                            let item_url = item.url.clone();
                            let item_title = item.title.clone();
                            let item_path = item.file_path.clone();
                            let favicon = shell.favicon_for_url(&item.url).cloned();
                            let is_unread = item.status == ReadingStatus::Unread;
                            let is_reading = item.status == ReadingStatus::Reading;
                            let is_archived = item.status == ReadingStatus::Archived;
                            let next_status = if is_archived {
                                ReadingStatus::Unread
                            } else {
                                ReadingStatus::Archived
                            };
                            let status_icon = if is_archived { Icon::Undo } else { Icon::Check };
                            let status_tip = if is_archived {
                                "Mark unread"
                            } else {
                                "Archive article"
                            };
                            let row_group: SharedString = format!("read-row-{idx}").into();
                            let actions_group = row_group.clone();

                            div()
                                .id(("read-item", idx))
                                .group(row_group)
                                .role(Role::Button)
                                .when(is_maximized, |c| {
                                    c.w(px(340.))
                                        .p(px(12.))
                                        .rounded(px(8.))
                                        .bg(rgb(theme.background))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                })
                                .when(!is_maximized, |r| {
                                    r.w_full()
                                        .min_h(px(40.))
                                        .px(px(8.))
                                        .py(px(6.))
                                        .rounded(px(6.))
                                })
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_reading_list_item(
                                        item_id,
                                        item_url.clone(),
                                        item_title.clone(),
                                        item_path.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .relative()
                                                .flex_none()
                                                .size(px(18.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(render_site_favicon(
                                                    favicon.as_ref(),
                                                    &item.url,
                                                    16.,
                                                    theme.muted,
                                                    false,
                                                ))
                                                .when(is_unread, |f| {
                                                    f.child(
                                                        div()
                                                            .absolute()
                                                            .top(px(-1.))
                                                            .right(px(-1.))
                                                            .size(px(6.))
                                                            .rounded_full()
                                                            .bg(rgb(theme.accent)),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.))
                                                .child(
                                                    div()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_size(px(theme.text_ui()))
                                                        .text_color(rgb(if is_unread {
                                                            theme.foreground
                                                        } else {
                                                            theme.secondary
                                                        }))
                                                        .truncate()
                                                        .child(item.title),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(5.))
                                                        .child(
                                                            div()
                                                                .truncate()
                                                                .text_size(px(theme.text_meta()))
                                                                .text_color(rgb(theme.muted))
                                                                .child(format!(
                                                                    "{} · {} min",
                                                                    item.site, read_min
                                                                )),
                                                        )
                                                        .when(is_reading, |r| {
                                                            r.child(kit::badge(
                                                                "Reading",
                                                                theme.wash,
                                                                theme.accent,
                                                                theme,
                                                            ))
                                                        }),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(px(2.))
                                        .when(!is_maximized, |el| {
                                            el.opacity(0.)
                                                .group_hover(actions_group, |s| s.opacity(1.))
                                        })
                                        .child(kit::icon_btn(
                                            ("read-toggle-status", idx),
                                            status_icon,
                                            status_tip,
                                            None,
                                            false,
                                            true,
                                            move |this, _, cx| {
                                                this.set_reading_item_status(
                                                    item_id,
                                                    next_status,
                                                    cx,
                                                );
                                            },
                                            theme,
                                            cx,
                                        ))
                                        .child(kit::icon_btn(
                                            ("read-delete", idx),
                                            Icon::Trash,
                                            "Delete reading item",
                                            None,
                                            true,
                                            true,
                                            move |this, _, cx| {
                                                this.delete_reading_item(item_id, cx);
                                            },
                                            theme,
                                            cx,
                                        )),
                                )
                        }))
                    }
                }),
        );

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(header)
        .child(list_body)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// 4. SAVED SURFACE (Search + Merged Current-Page Strip + Folder Groups + Footer)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_saved_tab(
    shell: &Shell,
    info: RightPanelInfo,
    panel: &RightPanelState,
    is_maximized: bool,
    saved_filter: &Entity<InputState>,
    bookmark_folder_input: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let mut all_folders_set: BTreeSet<String> = info.bookmark_folders.iter().cloned().collect();
    for chip in extract_bookmark_path_chips(&info.bookmarks) {
        if !chip.starts_with('#') {
            all_folders_set.insert(chip);
        }
    }
    let all_folders: Vec<String> = all_folders_set.into_iter().collect();
    let selected_tag = panel.saved_tag_filter.clone();
    let total_bookmarks = info.bookmarks.len();
    let filtered: Vec<BookmarkRecord> =
        filter_bookmarks(&info.bookmarks, &info.saved_query, selected_tag.as_deref())
            .into_iter()
            .cloned()
            .collect();
    let has_unfiled = info.bookmarks.iter().any(|bm| {
        omasium_library::decode_path_tags(&bm.path_tags)
            .0
            .is_empty()
    });
    let hover_bg = theme.hover_fill();
    let active_bm = info.active_bookmark.clone();
    let active_bm_folder = active_bm
        .as_ref()
        .map(|bm| omasium_library::decode_path_tags(&bm.path_tags).0)
        .filter(|s| !s.is_empty());
    let selected_folder_for_save = selected_tag
        .as_deref()
        .filter(|t| *t != "__unfiled__")
        .map(str::to_owned);

    // Merged 32 px current-page strip (replaces both the separate Save button AND Current-page-folder box!).
    let current_page_strip: AnyElement = if let Some(ref bm) = active_bm {
        let active_id = bm.id;
        let folder_label = active_bm_folder
            .clone()
            .unwrap_or_else(|| "Unfiled".to_owned());
        let picker_open = panel.editing_active_bookmark_folder;
        let folder_choices = all_folders.clone();
        let current_folder = active_bm_folder.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .h(px(32.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .bg(rgb(theme.wash))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("saved-toggle-current")
                            .role(Role::Button)
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(theme.text_meta()))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.foreground))
                            .tooltip(keybind_tooltip("Remove bookmark", Some("Ctrl D"), theme))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_bookmark_active(cx);
                            }))
                            .child(icon_svg(Icon::BookmarkFilled, 12., theme.accent))
                            .child("Saved in"),
                    )
                    .child(
                        div()
                            .id("saved-active-folder-pill")
                            .role(Role::Button)
                            .cursor_pointer()
                            .h(px(22.))
                            .px(px(7.))
                            .rounded(px(5.))
                            .bg(rgb(if picker_open {
                                theme.selection
                            } else {
                                theme.background
                            }))
                            .border_1()
                            .border_color(rgb(if picker_open {
                                theme.accent
                            } else {
                                theme.hairline
                            }))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .font_family(theme.font_mono.clone())
                            .text_size(px(10.5))
                            .text_color(rgb(theme.foreground))
                            .hover(move |s| s.border_color(rgb(theme.accent)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.right_panel.editing_active_bookmark_folder =
                                    !this.right_panel.editing_active_bookmark_folder;
                                cx.notify();
                            }))
                            .child(icon_svg(Icon::Folder, 11., theme.accent))
                            .child(folder_label)
                            .child(icon_svg(Icon::ChevronDown, 10., theme.muted)),
                    ),
            )
            .when(picker_open, |el| {
                el.child(render_bookmark_folder_picker_card(
                    active_id,
                    current_folder.as_deref(),
                    &folder_choices,
                    true,
                    theme,
                    cx,
                ))
            })
            .into_any_element()
    } else {
        let save_folder = selected_folder_for_save.clone();
        div()
            .id("saved-toggle-current")
            .role(Role::Button)
            .cursor_pointer()
            .h(px(32.))
            .px(px(8.))
            .rounded(px(6.))
            .bg(rgb(theme.background))
            .border_1()
            .border_color(rgb(theme.hairline))
            .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .text_size(px(theme.text_meta()))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(theme.muted))
            .tooltip(keybind_tooltip("Save bookmark", Some("Ctrl D"), theme))
            .on_click(cx.listener(move |this, _, _, cx| {
                if save_folder.is_some() {
                    this.save_active_bookmark_in_folder(save_folder.as_deref(), cx);
                } else {
                    this.toggle_bookmark_active(cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(icon_svg(Icon::Bookmark, 12., theme.muted))
                    .child("Save this page"),
            )
            .child(
                div()
                    .font_family(theme.font_mono.clone())
                    .text_size(px(10.))
                    .text_color(rgb(theme.muted))
                    .child("Ctrl D"),
            )
            .into_any_element()
    };

    let header = div()
        .flex_none()
        .pl(px(12.))
        .pr(px(16.))
        .py(px(10.))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(kit::search_field(saved_filter, false, theme))
                .child(
                    div()
                        .id("saved-new-folder-btn")
                        .role(Role::Button)
                        .aria_label("New bookmark folder")
                        .flex_none()
                        .cursor_pointer()
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(px(6.))
                        .bg(rgb(if panel.creating_bookmark_folder {
                            theme.selection
                        } else {
                            theme.background
                        }))
                        .border_1()
                        .border_color(rgb(if panel.creating_bookmark_folder {
                            theme.accent
                        } else {
                            theme.hairline
                        }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .tooltip(keybind_tooltip("New bookmark folder", None, theme))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_new_bookmark_folder_input(window, cx);
                        }))
                        .child(icon_svg(
                            Icon::Folder,
                            13.,
                            if panel.creating_bookmark_folder {
                                theme.accent
                            } else {
                                theme.muted
                            },
                        )),
                ),
        )
        .when(panel.creating_bookmark_folder, |col| {
            let err_msg = panel.new_bookmark_folder_error.clone();
            col.child(
                kit::card(theme)
                    .p(px(6.))
                    .border_color(rgb(if err_msg.is_some() {
                        theme.warning
                    } else {
                        theme.accent
                    }))
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "escape" {
                            this.cancel_new_bookmark_folder_input(window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .child(icon_svg(Icon::Folder, 13., theme.accent))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(24.))
                                    .px(px(6.))
                                    .rounded(px(5.))
                                    .bg(rgb(theme.field))
                                    .border_1()
                                    .border_color(rgb(theme.hairline))
                                    .flex()
                                    .items_center()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(FilterInput::new(bookmark_folder_input)),
                                    ),
                            )
                            .child(
                                div()
                                    .id("saved-new-folder-create")
                                    .role(Role::Button)
                                    .h(px(24.))
                                    .px(px(8.))
                                    .rounded(px(5.))
                                    .bg(rgb(theme.selection))
                                    .border_1()
                                    .border_color(rgb(theme.accent))
                                    .flex()
                                    .items_center()
                                    .cursor_pointer()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.accent))
                                    .hover(move |s| s.bg(rgb(hover_bg)))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_new_bookmark_folder(window, cx);
                                    }))
                                    .child("Create"),
                            ),
                    )
                    .when_some(err_msg, |el, msg| {
                        el.child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgb(theme.warning))
                                .child(msg),
                        )
                    }),
            )
        })
        .when(!all_folders.is_empty(), |col| {
            col.child(
                div()
                    .id("saved-chip-strip")
                    .w_full()
                    .overflow_x_scroll()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(kit::filter_chip(
                        "saved-chip-all",
                        "All",
                        selected_tag.is_none(),
                        None,
                        false,
                        |this, _, cx| this.set_saved_tag_filter(None, cx),
                        theme,
                        cx,
                    ))
                    .when(has_unfiled, |row| {
                        row.child(kit::filter_chip(
                            "saved-chip-unfiled",
                            "Unfiled",
                            selected_tag.as_deref() == Some("__unfiled__"),
                            None,
                            false,
                            |this, _, cx| this.set_saved_tag_filter(Some("__unfiled__".into()), cx),
                            theme,
                            cx,
                        ))
                    })
                    .children(all_folders.iter().enumerate().map(|(i, chip)| {
                        let active = selected_tag.as_deref() == Some(chip.as_str());
                        let chip_click = chip.clone();
                        kit::filter_chip(
                            ("saved-chip", i),
                            chip.clone(),
                            active,
                            Some(Icon::Folder),
                            true,
                            move |this, _, cx| {
                                this.set_saved_tag_filter(Some(chip_click.clone()), cx)
                            },
                            theme,
                            cx,
                        )
                    })),
            )
        })
        .child(current_page_strip);

    let editing_bm_id = panel.editing_bookmark_folder_id;
    let folder_choices_for_rows = all_folders.clone();
    let render_bookmark_row = |idx: usize,
                               bm: BookmarkRecord,
                               show_folder_badge: bool|
     -> AnyElement {
        let bm_id = bm.id;
        let bm_url = bm.url.clone();
        let (bm_folder, bm_extra_tags) = omasium_library::decode_path_tags(&bm.path_tags);
        let current_folder_opt = (!bm_folder.is_empty()).then_some(bm_folder.clone());
        let favicon = shell.favicon_for_url(&bm.url).cloned();
        let row_group: SharedString = format!("saved-row-{idx}").into();
        let actions_group = row_group.clone();
        let host_label = {
            let h = host_from_url(&bm.canonical_url);
            if h.is_empty() {
                strip_url_scheme(&bm.canonical_url)
            } else {
                h
            }
        };
        let picker_open = editing_bm_id == Some(bm_id);

        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .when(is_maximized, |c| c.w(px(340.)))
            .child(
                div()
                    .id(("saved-row", idx))
                    .group(row_group)
                    .role(Role::Button)
                    .when(is_maximized, |c| {
                        c.w_full()
                            .p(px(12.))
                            .rounded(px(8.))
                            .bg(rgb(theme.background))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                    })
                    .when(!is_maximized, |r| {
                        r.w_full()
                            .min_h(px(40.))
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(6.))
                    })
                    .cursor_pointer()
                    .when(picker_open, |el| el.bg(rgb(theme.wash)))
                    .hover(move |s| s.bg(rgb(hover_bg)))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.navigate_to(
                            super::cef_engine::Page::from_stored_url(&bm_url),
                            window,
                            cx,
                        );
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(render_site_favicon(
                                favicon.as_ref(),
                                &bm.url,
                                16.,
                                theme.muted,
                                false,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .truncate()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_size(px(theme.text_ui()))
                                            .text_color(rgb(theme.foreground))
                                            .child(bm.title),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(theme.text_meta()))
                                                    .text_color(rgb(theme.muted))
                                                    .child(host_label),
                                            )
                                            .when(show_folder_badge && !bm_folder.is_empty(), |r| {
                                                r.child(kit::badge(
                                                    bm_folder.clone(),
                                                    theme.wash,
                                                    theme.accent,
                                                    theme,
                                                ))
                                            })
                                            .children(bm_extra_tags.into_iter().take(2).map(
                                                |tag| {
                                                    kit::badge(
                                                        format!("#{tag}"),
                                                        theme.wash,
                                                        theme.muted,
                                                        theme,
                                                    )
                                                },
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .when(!picker_open && !is_maximized, |el| {
                                el.opacity(0.).group_hover(actions_group, |s| s.opacity(1.))
                            })
                            .child(kit::icon_btn(
                                ("saved-move-folder", idx),
                                Icon::Folder,
                                "Move to folder",
                                None,
                                false,
                                true,
                                move |this, _, cx| {
                                    this.toggle_bookmark_folder_picker(bm_id, cx);
                                },
                                theme,
                                cx,
                            ))
                            .child(kit::icon_btn(
                                ("saved-delete", idx),
                                Icon::Trash,
                                "Remove bookmark",
                                None,
                                true,
                                true,
                                move |this, _, cx| {
                                    this.delete_bookmark_by_id(bm_id, cx);
                                },
                                theme,
                                cx,
                            )),
                    ),
            )
            .when(picker_open, |col| {
                col.child(render_bookmark_folder_picker_card(
                    bm_id,
                    current_folder_opt.as_deref(),
                    &folder_choices_for_rows,
                    false,
                    theme,
                    cx,
                ))
            })
            .into_any_element()
    };

    let show_grouped_tree =
        selected_tag.is_none() && info.saved_query.trim().is_empty() && !all_folders.is_empty();

    let list_body = div()
        .id("saved-panel-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .pl(px(if is_maximized { 24. } else { 8. }))
        .pr(px(if is_maximized { 24. } else { 12. }))
        .py(px(if is_maximized { 20. } else { 8. }))
        .flex()
        .flex_col()
        .when(is_maximized, |el| el.items_center())
        .child(
            div()
                .w_full()
                .when(is_maximized && !show_grouped_tree, |inner| {
                    inner
                        .max_w(px(1100.))
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.))
                })
                .when(!is_maximized || show_grouped_tree, |inner| {
                    inner
                        .when(is_maximized, |m| m.max_w(px(820.)))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                })
                .map(|el| {
                    if show_grouped_tree {
                        let mut row_uid = 0usize;
                        let mut grouped_sections: Vec<AnyElement> = Vec::new();
                        for (f_idx, folder_path) in all_folders.iter().enumerate() {
                            let collapsed = panel.collapsed_bookmark_folders.contains(folder_path);
                            let in_folder: Vec<BookmarkRecord> = filtered
                                .iter()
                                .filter(|bm| {
                                    omasium_library::decode_path_tags(&bm.path_tags).0
                                        == *folder_path
                                })
                                .cloned()
                                .collect();
                            let count = in_folder.len();
                            let f_toggle = folder_path.clone();
                            let f_save = folder_path.clone();
                            let f_del = folder_path.clone();
                            let f_group: SharedString = format!("bm-folder-hdr-{f_idx}").into();
                            let f_act_grp = f_group.clone();

                            let rows: Vec<AnyElement> = if collapsed {
                                Vec::new()
                            } else {
                                in_folder
                                    .into_iter()
                                    .map(|bm| {
                                        let id = row_uid;
                                        row_uid += 1;
                                        render_bookmark_row(id, bm, false)
                                    })
                                    .collect()
                            };

                            grouped_sections.push(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .id(("bm-folder-row", f_idx))
                                            .group(f_group)
                                            .role(Role::Button)
                                            .aria_label(format!("Bookmark folder {folder_path}"))
                                            .h(px(28.))
                                            .px(px(8.))
                                            .rounded(px(6.))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .hover(move |s| s.bg(rgb(hover_bg)))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_bookmark_folder_collapsed(
                                                    f_toggle.clone(),
                                                    cx,
                                                );
                                            }))
                                            .child(icon_svg(
                                                if collapsed {
                                                    Icon::ChevronRight
                                                } else {
                                                    Icon::ChevronDown
                                                },
                                                11.,
                                                theme.muted,
                                            ))
                                            .child(icon_svg(
                                                Icon::Folder,
                                                13.,
                                                if count > 0 { theme.accent } else { theme.muted },
                                            ))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_size(px(theme.text_ui()))
                                                    .text_color(rgb(theme.foreground))
                                                    .child(folder_path.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(2.))
                                                    .opacity(0.)
                                                    .group_hover(f_act_grp, |s| s.opacity(1.))
                                                    .child(kit::icon_btn(
                                                        ("bm-folder-save-here", f_idx),
                                                        Icon::Plus,
                                                        "Save current page here",
                                                        None,
                                                        false,
                                                        true,
                                                        move |this, _, cx| {
                                                            this.save_active_bookmark_in_folder(
                                                                Some(&f_save),
                                                                cx,
                                                            );
                                                        },
                                                        theme,
                                                        cx,
                                                    ))
                                                    .child(kit::icon_btn(
                                                        ("bm-folder-del", f_idx),
                                                        Icon::Trash,
                                                        "Remove folder (keeps bookmarks)",
                                                        None,
                                                        true,
                                                        true,
                                                        move |this, _, cx| {
                                                            this.delete_bookmark_folder(&f_del, cx);
                                                        },
                                                        theme,
                                                        cx,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .font_family(theme.font_mono.clone())
                                                    .text_size(px(10.))
                                                    .text_color(rgb(theme.muted))
                                                    .child(count.to_string()),
                                            ),
                                    )
                                    .when(!collapsed, |sec| {
                                        sec.child(
                                            div()
                                                .ml(px(12.))
                                                .pl(px(8.))
                                                .border_l_1()
                                                .border_color(rgb(theme.hairline))
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.))
                                                .map(|inner| {
                                                    if rows.is_empty() {
                                                        inner.child(
                                                            div()
                                                                .px(px(8.))
                                                                .py(px(4.))
                                                                .text_size(px(theme.text_meta()))
                                                                .text_color(rgb(theme.muted))
                                                                .child("Empty folder"),
                                                        )
                                                    } else {
                                                        inner.children(rows)
                                                    }
                                                }),
                                        )
                                    })
                                    .into_any_element(),
                            );
                        }

                        let unfiled: Vec<BookmarkRecord> = filtered
                            .iter()
                            .filter(|bm| {
                                omasium_library::decode_path_tags(&bm.path_tags)
                                    .0
                                    .is_empty()
                            })
                            .cloned()
                            .collect();
                        if !unfiled.is_empty() {
                            let unfiled_count = unfiled.len();
                            let unfiled_rows: Vec<AnyElement> = unfiled
                                .into_iter()
                                .map(|bm| {
                                    let id = row_uid;
                                    row_uid += 1;
                                    render_bookmark_row(id, bm, false)
                                })
                                .collect();
                            grouped_sections.push(
                                div()
                                    .mt(px(4.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(kit::group_header("Unfiled", unfiled_count, theme))
                                    .children(unfiled_rows)
                                    .into_any_element(),
                            );
                        }
                        el.children(grouped_sections)
                    } else if filtered.is_empty() {
                        if total_bookmarks == 0 {
                            el.child(kit::empty_state(
                                Icon::Bookmark,
                                "No bookmarks yet",
                                "Ctrl D saves the current page.",
                                Some(kit::empty_primary_btn(
                                    "saved-empty-save",
                                    "Save this page",
                                    |this, _, cx| this.toggle_bookmark_active(cx),
                                    theme,
                                    cx,
                                )),
                                Some(kit::empty_ghost_btn(
                                    "saved-empty-import",
                                    "Import bookmarks…",
                                    |this, window, cx| {
                                        this.import_bookmarks_html_default(window, cx);
                                    },
                                    theme,
                                    cx,
                                )),
                                theme,
                            ))
                        } else {
                            el.child(kit::empty_state(
                                Icon::Bookmark,
                                "No matching bookmarks",
                                "Try a different search term or folder.",
                                None,
                                None,
                                theme,
                            ))
                        }
                    } else {
                        el.children(
                            filtered
                                .into_iter()
                                .enumerate()
                                .map(|(idx, bm)| render_bookmark_row(idx, bm, true)),
                        )
                    }
                }),
        );

    let count_text = if all_folders.is_empty() {
        format!("{} saved", total_bookmarks)
    } else {
        format!(
            "{} saved · {} {}",
            total_bookmarks,
            all_folders.len(),
            if all_folders.len() == 1 {
                "folder"
            } else {
                "folders"
            }
        )
    };

    let footer = div()
        .flex_none()
        .h(px(28.))
        .pl(px(12.))
        .pr(px(16.))
        .border_t_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(
            div()
                .font_family(theme.font_mono.clone())
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child(count_text),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(kit::empty_ghost_btn(
                    "saved-import-html",
                    "Import",
                    |this, window, cx| this.import_bookmarks_html_default(window, cx),
                    theme,
                    cx,
                ))
                .child(kit::empty_ghost_btn(
                    "saved-export-html",
                    "Export",
                    |this, window, cx| this.export_bookmarks_html_default(window, cx),
                    theme,
                    cx,
                )),
        );

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(header)
        .child(list_body)
        .child(footer)
        .into_any_element()
}

fn render_bookmark_folder_picker_card(
    bookmark_id: Ulid,
    current_folder: Option<&str>,
    folders: &[String],
    for_active_bar: bool,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let prefix = if for_active_bar { "active" } else { "row" };
    let bm_key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bookmark_id.hash(&mut h);
        prefix.hash(&mut h);
        h.finish() as usize
    };
    let is_unfiled = current_folder.is_none();

    kit::card(theme)
        .p(px(6.))
        .gap(px(2.))
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .child(
            div()
                .px(px(6.))
                .pb(px(2.))
                .child(kit::section_label("Move to folder", theme)),
        )
        .child(
            div()
                .id(("bm-pick-unfiled", bm_key))
                .role(Role::Button)
                .px(px(6.))
                .py(px(4.))
                .rounded(px(5.))
                .cursor_pointer()
                .when(is_unfiled, |el| el.bg(rgb(theme.selection)))
                .hover(move |s| s.bg(rgb(hover_bg)))
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.foreground))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.move_bookmark_to_folder(bookmark_id, None, cx);
                }))
                .child("Unfiled")
                .when(is_unfiled, |el| {
                    el.child(icon_svg(Icon::Check, 11., theme.accent))
                }),
        )
        .children(folders.iter().enumerate().map(|(i, folder)| {
            let selected = current_folder == Some(folder.as_str());
            let target_folder = folder.clone();
            div()
                .id(("bm-pick-folder", bm_key.wrapping_add(i + 1)))
                .role(Role::Button)
                .px(px(6.))
                .py(px(4.))
                .rounded(px(5.))
                .cursor_pointer()
                .when(selected, |el| el.bg(rgb(theme.selection)))
                .hover(move |s| s.bg(rgb(hover_bg)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .font_family(theme.font_mono.clone())
                .text_size(px(10.5))
                .text_color(rgb(theme.foreground))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.move_bookmark_to_folder(bookmark_id, Some(&target_folder), cx);
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(icon_svg(Icon::Folder, 11., theme.accent))
                        .child(div().truncate().child(folder.clone())),
                )
                .when(selected, |el| {
                    el.child(icon_svg(Icon::Check, 11., theme.accent))
                })
        }))
        .child(
            div()
                .id(("bm-pick-new-folder", bm_key))
                .role(Role::Button)
                .mt(px(2.))
                .pt(px(4.))
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .px(px(6.))
                .py(px(3.))
                .rounded(px(5.))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .flex()
                .items_center()
                .gap(px(5.))
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.accent))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.right_panel.editing_bookmark_folder_id = None;
                    this.right_panel.editing_active_bookmark_folder = false;
                    this.open_new_bookmark_folder_input(window, cx);
                }))
                .child(icon_svg(Icon::Plus, 11., theme.accent))
                .child("New folder…"),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// 5. HISTORY SURFACE (Dedicated Renderer · Time Buckets · More-from-Site)
// ---------------------------------------------------------------------------

fn render_history_tab(
    shell: &Shell,
    info: RightPanelInfo,
    is_maximized: bool,
    history_filter: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let has_query = !info.history_query.trim().is_empty();
    let active_canon = canonical_url(&info.url);

    let header = div()
        .flex_none()
        .pl(px(12.))
        .pr(px(16.))
        .py(px(10.))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .child(kit::search_field(history_filter, false, theme));

    // Group visits cleanly into Today / Yesterday / Weekday / YYYY-MM-DD preserving order.
    let mut bucket_order: Vec<String> = Vec::new();
    let mut buckets: BTreeMap<String, Vec<ArchiveEntry>> = BTreeMap::new();
    for entry in info.visited_entries {
        let label = entry.timestamp_ms.map_or_else(
            || "Earlier".to_owned(),
            |ts| history_bucket(ts, info.now_wall_ms),
        );
        if !buckets.contains_key(&label) {
            bucket_order.push(label.clone());
        }
        buckets.entry(label).or_default().push(entry);
    }

    let list_body = div()
        .id("history-visited-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .pl(px(if is_maximized { 24. } else { 8. }))
        .pr(px(if is_maximized { 24. } else { 12. }))
        .py(px(if is_maximized { 20. } else { 8. }))
        .flex()
        .flex_col()
        .when(is_maximized, |el| el.items_center())
        .child(
            div()
                .w_full()
                .when(is_maximized, |inner| inner.max_w(px(760.)))
                .flex()
                .flex_col()
                .gap(px(8.))
                .map(|col| {
                    if info.is_private {
                        col.child(kit::empty_state(
                            Icon::PrivateMask,
                            "Private browsing",
                            "Private window visits are never saved to history.",
                            None,
                            None,
                            theme,
                        ))
                    } else if bucket_order.is_empty() {
                        if has_query {
                            col.child(kit::empty_state(
                                Icon::History,
                                "No matches",
                                "No visited pages matched that search.",
                                None,
                                Some(kit::empty_ghost_btn(
                                    "history-clear-search",
                                    "Clear search",
                                    |this, window, cx| this.clear_history_filter(window, cx),
                                    theme,
                                    cx,
                                )),
                                theme,
                            ))
                        } else {
                            col.child(kit::empty_state(
                                Icon::History,
                                "No history yet",
                                "Pages you visit appear here grouped by day.",
                                None,
                                None,
                                theme,
                            ))
                        }
                    } else {
                        let mut global_idx = 0usize;
                        let mut groups_el: Vec<AnyElement> = Vec::new();
                        for bucket_name in bucket_order {
                            let Some(entries) = buckets.remove(&bucket_name) else {
                                continue;
                            };
                            let count = entries.len();
                            let rows: Vec<AnyElement> = entries
                                .into_iter()
                                .map(|entry| {
                                    let idx = global_idx;
                                    global_idx += 1;
                                    let url = entry.url.clone().unwrap_or_default();
                                    let url_cur = url.clone();
                                    let url_mid = url.clone();
                                    let url_new = url.clone();
                                    let site_host = host_from_url(&url);
                                    let is_current = !active_canon.is_empty()
                                        && canonical_url(&url) == active_canon;
                                    let favicon = shell.favicon_for_url(&url).cloned();
                                    let time_label = format_hhmm(entry.timestamp_ms);
                                    let host_display = if !site_host.is_empty() {
                                        site_host.clone()
                                    } else if !entry.meta.is_empty() {
                                        entry.meta.clone()
                                    } else {
                                        strip_url_scheme(&url)
                                    };
                                    let row_group: SharedString =
                                        format!("panel-hist-row-{idx}").into();
                                    let time_group = row_group.clone();
                                    let act_group = row_group.clone();

                                    div()
                                        .id(("panel-hist-visit", idx))
                                        .group(row_group)
                                        .role(Role::Button)
                                        .w_full()
                                        .min_h(px(40.))
                                        .px(px(8.))
                                        .py(px(6.))
                                        .rounded(px(6.))
                                        .when(is_current, |el| {
                                            el.bg(rgb(theme.wash))
                                                .border_l_2()
                                                .border_color(rgb(theme.accent))
                                        })
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .on_mouse_down(
                                            MouseButton::Middle,
                                            cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                if !url_mid.is_empty() {
                                                    this.open_page_in_new_tab(
                                                        super::cef_engine::Page::from_stored_url(
                                                            &url_mid,
                                                        ),
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            }),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if !url_cur.is_empty() {
                                                this.navigate_to(
                                                    super::cef_engine::Page::from_stored_url(
                                                        &url_cur,
                                                    ),
                                                    window,
                                                    cx,
                                                );
                                            }
                                        }))
                                        .child(render_site_favicon(
                                            favicon.as_ref(),
                                            &url,
                                            16.,
                                            theme.muted,
                                            false,
                                        ))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.))
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_size(px(theme.text_ui()))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(theme.foreground))
                                                        .child(entry.title),
                                                )
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_size(px(theme.text_meta()))
                                                        .text_color(rgb(theme.muted))
                                                        .child(host_display),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .relative()
                                                .flex_none()
                                                .w(px(46.))
                                                .h(px(22.))
                                                .flex()
                                                .items_center()
                                                .justify_end()
                                                .child(
                                                    div()
                                                        .font_family(theme.font_mono.clone())
                                                        .text_size(px(10.))
                                                        .text_color(rgb(theme.muted))
                                                        .group_hover(time_group, |s| s.opacity(0.))
                                                        .child(time_label),
                                                )
                                                .child(
                                                    div()
                                                        .absolute()
                                                        .inset_0()
                                                        .flex()
                                                        .items_center()
                                                        .justify_end()
                                                        .gap(px(2.))
                                                        .opacity(0.)
                                                        .group_hover(act_group, |s| s.opacity(1.))
                                                        .when(!site_host.is_empty(), |bar| {
                                                            let host_filter = site_host.clone();
                                                            bar.child(kit::icon_btn(
                                                                ("panel-hist-site", idx),
                                                                Icon::Search,
                                                                "More from this site",
                                                                None,
                                                                false,
                                                                true,
                                                                move |this, window, cx| {
                                                                    this.filter_history_by_host(
                                                                        host_filter.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                                theme,
                                                                cx,
                                                            ))
                                                        })
                                                        .child(kit::icon_btn(
                                                            ("panel-hist-newtab", idx),
                                                            Icon::ExternalLink,
                                                            "Open in new tab",
                                                            None,
                                                            false,
                                                            true,
                                                            move |this, window, cx| {
                                                                if !url_new.is_empty() {
                                                                    this.open_page_in_new_tab(
                                                                        super::cef_engine::Page::from_stored_url(
                                                                            &url_new,
                                                                        ),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                }
                                                            },
                                                            theme,
                                                            cx,
                                                        )),
                                                ),
                                        )
                                        .into_any_element()
                                })
                                .collect();

                            groups_el.push(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(kit::group_header(bucket_name, count, theme))
                                    .children(rows)
                                    .into_any_element(),
                            );
                        }
                        col.children(groups_el)
                    }
                })
                .when(!info.is_private, |col| {
                    col.child(
                        div()
                            .id("history-open-full-archive")
                            .role(Role::Button)
                            .aria_label("Open full Archive")
                            .mt(px(4.))
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .tooltip(keybind_tooltip("Open full Archive", Some("Ctrl H"), theme))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_archive_at_scope(ArchiveScope::Visited, window, cx);
                            }))
                            .child("Open full Archive")
                            .child(icon_svg(Icon::ExternalLink, 12., theme.muted)),
                    )
                }),
        );

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(header)
        .child(list_body)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// 6. DOWNLOADS SURFACE (Dedicated Renderer · Active Cards + Unified Recent Rows)
// ---------------------------------------------------------------------------

pub fn open_path_with_xdg(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("File no longer exists on disk".into());
    }
    Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("Failed to open file: {err}"))?;
    Ok(())
}

pub fn reveal_path_in_folder(path: &Path) -> Result<(), String> {
    let dir = path.parent().unwrap_or(path);
    if !dir.exists() {
        return Err("Download folder does not exist".into());
    }
    Command::new("xdg-open")
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("Failed to reveal folder: {err}"))?;
    Ok(())
}

fn format_bytes_compact(bytes: i64) -> String {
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

struct UnifiedRecentDownload {
    filename: String,
    url: String,
    path: String,
    size_bytes: i64,
    timestamp_ms: i64,
    state: DownloadState,
}

fn render_downloads_tab(
    info: RightPanelInfo,
    is_maximized: bool,
    downloads_filter: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let query_lower = info.downloads_query.trim().to_ascii_lowercase();

    let header = div()
        .flex_none()
        .pl(px(12.))
        .pr(px(16.))
        .py(px(10.))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .child(kit::search_field(downloads_filter, false, theme));

    let mut active_downloads: Vec<LiveDownloadItem> = Vec::new();
    let mut recent_downloads: Vec<UnifiedRecentDownload> = Vec::new();
    let mut seen_store_ids = BTreeSet::new();

    for dl in info.live_downloads {
        if let Some(sid) = dl.store_id {
            seen_store_ids.insert(sid);
        }
        let matches = query_lower.is_empty()
            || dl.filename.to_ascii_lowercase().contains(&query_lower)
            || dl.url.to_ascii_lowercase().contains(&query_lower)
            || dl.full_path.to_ascii_lowercase().contains(&query_lower);
        if !matches {
            continue;
        }
        if matches!(dl.state, DownloadState::InProgress | DownloadState::Paused) {
            active_downloads.push(dl);
        } else {
            recent_downloads.push(UnifiedRecentDownload {
                filename: dl.filename,
                url: dl.url,
                path: dl.full_path,
                size_bytes: if dl.total_bytes > 0 {
                    dl.total_bytes
                } else {
                    dl.received_bytes
                },
                timestamp_ms: dl.started_at_ms,
                state: dl.state,
            });
        }
    }

    if !info.is_private {
        for rec in info.persisted_downloads {
            if seen_store_ids.contains(&rec.id) {
                continue;
            }
            let matches = query_lower.is_empty()
                || rec.filename.to_ascii_lowercase().contains(&query_lower)
                || rec.url.to_ascii_lowercase().contains(&query_lower)
                || rec.target_path.to_ascii_lowercase().contains(&query_lower);
            if !matches {
                continue;
            }
            recent_downloads.push(UnifiedRecentDownload {
                filename: rec.filename,
                url: rec.url,
                path: rec.target_path,
                size_bytes: rec.total_bytes.unwrap_or(rec.received_bytes),
                timestamp_ms: rec.completed_at_ms.unwrap_or(rec.started_at_ms),
                state: rec.state,
            });
        }
    }

    active_downloads.sort_by(|a, b| {
        b.started_at_ms
            .cmp(&a.started_at_ms)
            .then_with(|| b.download_id.cmp(&a.download_id))
    });
    recent_downloads.sort_by_key(|a| std::cmp::Reverse(a.timestamp_ms));

    let is_empty = active_downloads.is_empty() && recent_downloads.is_empty();

    let mut recent_bucket_order: Vec<String> = Vec::new();
    let mut recent_buckets: BTreeMap<String, Vec<UnifiedRecentDownload>> = BTreeMap::new();
    for item in recent_downloads {
        let bucket = history_bucket(item.timestamp_ms, info.now_wall_ms);
        if !recent_buckets.contains_key(&bucket) {
            recent_bucket_order.push(bucket.clone());
        }
        recent_buckets.entry(bucket).or_default().push(item);
    }

    let list_body = div()
        .id("history-downloads-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .pl(px(if is_maximized { 24. } else { 8. }))
        .pr(px(if is_maximized { 24. } else { 12. }))
        .py(px(if is_maximized { 20. } else { 8. }))
        .flex()
        .flex_col()
        .when(is_maximized, |el| el.items_center())
        .child(
            div()
                .w_full()
                .when(is_maximized, |inner| inner.max_w(px(760.)))
                .flex()
                .flex_col()
                .gap(px(10.))
                .when(is_empty, |col| {
                    col.child(if query_lower.is_empty() {
                        kit::empty_state(
                            Icon::Download,
                            "No downloads yet",
                            "Files you download appear here with live progress.",
                            None,
                            None,
                            theme,
                        )
                    } else {
                        kit::empty_state(
                            Icon::Download,
                            "No matching downloads",
                            "Try clearing your search filter.",
                            None,
                            Some(kit::empty_ghost_btn(
                                "downloads-clear-search",
                                "Clear search",
                                |this, window, cx| this.clear_downloads_filter(window, cx),
                                theme,
                                cx,
                            )),
                            theme,
                        )
                    })
                })
                // Active Downloads Section (hairline cards; 2-up when Maximized)
                .when(!active_downloads.is_empty(), |col| {
                    let count = active_downloads.len();
                    col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(kit::group_header("Active", count, theme))
                            .child(
                                div()
                                    .w_full()
                                    .when(is_maximized, |g| {
                                        g.flex().flex_row().flex_wrap().gap(px(10.))
                                    })
                                    .when(!is_maximized, |g| g.flex().flex_col().gap(px(6.)))
                                    .children(active_downloads.into_iter().enumerate().map(
                                        |(idx, dl)| {
                                            let dl_id = dl.download_id;
                                            let is_paused = dl.state == DownloadState::Paused;
                                            let pct = if dl.total_bytes > 0 {
                                                ((dl.received_bytes.max(0).saturating_mul(100))
                                                    / dl.total_bytes)
                                                    .clamp(0, 100)
                                                    as i32
                                            } else {
                                                dl.percent_complete.clamp(0, 100)
                                            };
                                            let frac = (pct as f32) / 100.0;
                                            let ext = file_extension_badge(&dl.filename);
                                            let left_meta = if dl.total_bytes > 0 {
                                                format!(
                                                    "{pct}% · {} / {}",
                                                    format_bytes_compact(dl.received_bytes),
                                                    format_bytes_compact(dl.total_bytes)
                                                )
                                            } else {
                                                format!(
                                                    "{pct}% · {}",
                                                    format_bytes_compact(dl.received_bytes)
                                                )
                                            };
                                            let right_meta = if is_paused {
                                                "Paused".to_owned()
                                            } else if dl.current_speed > 0 {
                                                let spd = format!(
                                                    "{}/s",
                                                    format_bytes_compact(dl.current_speed)
                                                );
                                                if let Some(eta) = download_eta_secs(
                                                    dl.received_bytes,
                                                    dl.total_bytes,
                                                    dl.current_speed,
                                                ) {
                                                    format!("{spd} · {}", format_eta_compact(eta))
                                                } else {
                                                    spd
                                                }
                                            } else {
                                                String::new()
                                            };

                                            kit::card(theme)
                                                .id(("panel-dl-live", idx))
                                                .when(is_maximized, |c| c.w(px(374.)))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(8.))
                                                        .child(
                                                            div()
                                                                .flex_none()
                                                                .size(px(28.))
                                                                .rounded(px(6.))
                                                                .bg(rgb(theme.wash))
                                                                .flex()
                                                                .items_center()
                                                                .justify_center()
                                                                .font_family(
                                                                    theme.font_mono.clone(),
                                                                )
                                                                .text_size(px(10.))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(rgb(theme.accent))
                                                                .child(ext),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_size(px(theme.text_ui()))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(rgb(theme.foreground))
                                                                .child(dl.filename),
                                                        )
                                                        .child(
                                                            div()
                                                                .id((
                                                                    if is_paused {
                                                                        "panel-dl-resume"
                                                                    } else {
                                                                        "panel-dl-pause"
                                                                    },
                                                                    idx,
                                                                ))
                                                                .role(Role::Button)
                                                                .flex_none()
                                                                .cursor_pointer()
                                                                .h(px(22.))
                                                                .px(px(8.))
                                                                .rounded(px(5.))
                                                                .border_1()
                                                                .border_color(rgb(if is_paused {
                                                                    theme.accent
                                                                } else {
                                                                    theme.hairline
                                                                }))
                                                                .flex()
                                                                .items_center()
                                                                .text_size(px(theme.text_meta()))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(rgb(if is_paused {
                                                                    theme.accent
                                                                } else {
                                                                    theme.foreground
                                                                }))
                                                                .hover(move |s| s.bg(rgb(hover_bg)))
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        if is_paused {
                                                                            this.resume_download_by_id(
                                                                                dl_id, cx,
                                                                            );
                                                                        } else {
                                                                            this.pause_download_by_id(
                                                                                dl_id, cx,
                                                                            );
                                                                        }
                                                                    },
                                                                ))
                                                                .child(if is_paused {
                                                                    "Resume"
                                                                } else {
                                                                    "Pause"
                                                                }),
                                                        )
                                                        .child(kit::icon_btn(
                                                            ("panel-dl-cancel", idx),
                                                            Icon::Close,
                                                            "Cancel download",
                                                            None,
                                                            true,
                                                            false,
                                                            move |this, _, cx| {
                                                                this.cancel_download_by_id(
                                                                    dl_id, cx,
                                                                );
                                                            },
                                                            theme,
                                                            cx,
                                                        )),
                                                )
                                                .child(kit::progress_bar(
                                                    frac,
                                                    if is_paused {
                                                        theme.warning
                                                    } else {
                                                        theme.accent
                                                    },
                                                    theme,
                                                ))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap(px(6.))
                                                        .font_family(theme.font_mono.clone())
                                                        .text_size(px(theme.text_meta()))
                                                        .child(
                                                            div()
                                                                .truncate()
                                                                .text_color(rgb(theme.muted))
                                                                .child(left_meta),
                                                        )
                                                        .when(!right_meta.is_empty(), |row| {
                                                            row.child(
                                                                div()
                                                                    .flex_none()
                                                                    .text_color(rgb(if is_paused {
                                                                        theme.warning
                                                                    } else {
                                                                        theme.muted
                                                                    }))
                                                                    .child(right_meta),
                                                            )
                                                        }),
                                                )
                                        },
                                    )),
                            ),
                    )
                })
                // Unified Recent Downloads Section (time-grouped `list_row`s)
                .when(!recent_bucket_order.is_empty(), |col| {
                    let mut row_uid = 0usize;
                    let mut sections: Vec<AnyElement> = Vec::new();
                    for bucket_name in recent_bucket_order {
                        let Some(items) = recent_buckets.remove(&bucket_name) else {
                            continue;
                        };
                        let count = items.len();
                        let rows: Vec<AnyElement> = items
                            .into_iter()
                            .map(|item| {
                                let idx = row_uid;
                                row_uid += 1;
                                let ext = file_extension_badge(&item.filename);
                                let size_str = format_bytes_compact(item.size_bytes);
                                let host_str = host_from_url(&item.url);
                                let hhmm = format_hhmm(Some(item.timestamp_ms));
                                let mut meta_parts = vec![size_str];
                                if !host_str.is_empty() {
                                    meta_parts.push(host_str);
                                }
                                if !hhmm.is_empty() {
                                    meta_parts.push(hhmm);
                                }
                                let meta_line = meta_parts.join(" · ");
                                let open_path = item.path.clone();
                                let reveal_path = item.path.clone();
                                let drag_path = item.path.clone();
                                let drag_name = item.filename.clone();
                                let uri_export_path = item.path.clone();
                                let copy_url = item.url.clone();
                                let row_group: SharedString = format!("panel-dl-row-{idx}").into();
                                let act_group = row_group.clone();
                                let status_badge: Option<(&'static str, u32)> = match item.state {
                                    DownloadState::Failed => Some(("Failed", theme.danger)),
                                    DownloadState::Cancelled => Some(("Cancelled", theme.muted)),
                                    _ => None,
                                };

                                div()
                                    .id(("panel-dl-saved", idx))
                                    .group(row_group)
                                    .role(Role::Button)
                                    .w_full()
                                    .min_h(px(40.))
                                    .px(px(8.))
                                    .py(px(6.))
                                    .rounded(px(6.))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(hover_bg)))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if !open_path.is_empty() {
                                            this.open_download_file(open_path.clone(), window, cx);
                                        }
                                    }))
                                    .when(!drag_path.is_empty(), |el| {
                                        let payload = DownloadDragPayload::from_path(
                                            drag_name.clone(),
                                            drag_path.clone(),
                                        );
                                        el.on_drag(payload, move |p, _, _, cx| {
                                            cx.new(|_| DownloadDragGhost {
                                                filename: p.filename.clone(),
                                            })
                                        })
                                        .external_drag_payload(|p: &DownloadDragPayload, _, _| {
                                            p.to_external_drag_payload()
                                        })
                                    })
                                    .child(
                                        div()
                                            .flex_none()
                                            .size(px(28.))
                                            .rounded(px(6.))
                                            .bg(rgb(theme.background))
                                            .border_1()
                                            .border_color(rgb(theme.hairline))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .font_family(theme.font_mono.clone())
                                            .text_size(px(9.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme.muted))
                                            .child(ext),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.))
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(5.))
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_size(px(theme.text_ui()))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(rgb(theme.foreground))
                                                            .child(item.filename),
                                                    )
                                                    .when_some(status_badge, |r, (lbl, fg)| {
                                                        r.child(kit::badge(
                                                            lbl,
                                                            theme.wash,
                                                            fg,
                                                            theme,
                                                        ))
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(theme.text_meta()))
                                                    .text_color(rgb(theme.muted))
                                                    .child(meta_line),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .gap(px(2.))
                                            .when(!is_maximized, |el| {
                                                el.opacity(0.)
                                                    .group_hover(act_group, |s| s.opacity(1.))
                                            })
                                            .when(!reveal_path.is_empty(), |bar| {
                                                bar.child(kit::icon_btn(
                                                    ("panel-dl-uri", idx),
                                                    Icon::ExternalLink,
                                                    "Copy file URI (Wayland drag/paste)",
                                                    None,
                                                    false,
                                                    true,
                                                    move |this, window, cx| {
                                                        this.export_download_uri_live(
                                                            uri_export_path.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                    theme,
                                                    cx,
                                                ))
                                                .child(kit::icon_btn(
                                                    ("panel-dl-reveal", idx),
                                                    Icon::Folder,
                                                    "Show in folder",
                                                    None,
                                                    false,
                                                    true,
                                                    move |this, window, cx| {
                                                        this.reveal_download_folder(
                                                            reveal_path.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                    theme,
                                                    cx,
                                                ))
                                            })
                                            .when(!copy_url.is_empty(), |bar| {
                                                bar.child(kit::icon_btn(
                                                    ("panel-dl-copy-url", idx),
                                                    Icon::Copy,
                                                    "Copy source URL",
                                                    None,
                                                    false,
                                                    true,
                                                    move |this, window, cx| {
                                                        this.copy_text_with_toast(
                                                            copy_url.clone(),
                                                            "Copied source URL",
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                    theme,
                                                    cx,
                                                ))
                                            }),
                                    )
                                    .into_any_element()
                            })
                            .collect();

                        sections.push(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(kit::group_header(bucket_name, count, theme))
                                .children(rows)
                                .into_any_element(),
                        );
                    }
                    col.children(sections)
                }),
        );

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(header)
        .child(list_body)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_core::{ProfileId, UlidGenerator};
    use omasium_store::HlcTimestamp;

    #[test]
    fn switcher_density_and_surface_groups_cover_all_widths_cleanly() {
        assert_eq!(
            SwitcherDensity::for_width(280.0, false),
            SwitcherDensity::LabelsOnly
        );
        assert!(!SwitcherDensity::LabelsOnly.show_page_icons());
        assert!(!SwitcherDensity::LabelsOnly.show_library_icons());

        assert_eq!(
            SwitcherDensity::for_width(300.0, false),
            SwitcherDensity::PageIconsOnly
        );
        assert!(SwitcherDensity::PageIconsOnly.show_page_icons());
        assert!(!SwitcherDensity::PageIconsOnly.show_library_icons());

        assert_eq!(
            SwitcherDensity::for_width(380.0, false),
            SwitcherDensity::AllIcons
        );
        assert_eq!(
            SwitcherDensity::for_width(520.0, false),
            SwitcherDensity::AllIcons
        );
        assert!(SwitcherDensity::AllIcons.show_library_icons());

        assert_eq!(
            SwitcherDensity::for_width(1200.0, true),
            SwitcherDensity::SingleRowMaximized
        );

        let state = RightPanelState::default();
        let (page, library) = state.surface_groups();
        assert_eq!(
            page,
            vec![
                (0, RightPanelSurface::Tab(PanelTab::About)),
                (1, RightPanelSurface::Tab(PanelTab::Note)),
                (6, RightPanelSurface::Tab(PanelTab::Agent)),
            ]
        );
        assert_eq!(
            library,
            vec![
                (2, RightPanelSurface::Tab(PanelTab::Read)),
                (3, RightPanelSurface::Tab(PanelTab::Saved)),
                (4, RightPanelSurface::History),
                (5, RightPanelSurface::Downloads),
            ]
        );
    }

    #[test]
    fn right_panel_maximize_restore_and_resize_clamping_work_cleanly() {
        let mut state = RightPanelState::default();
        assert!(!state.open);
        assert!(!state.maximized);
        assert_eq!(state.width, RIGHT_PANEL_WIDTH);
        assert_eq!(
            state.tabs,
            vec![
                PanelTab::About,
                PanelTab::Note,
                PanelTab::Read,
                PanelTab::Saved,
                PanelTab::Agent,
            ]
        );

        assert!(state.toggle_maximize());
        assert!(state.open);
        assert!(state.maximized);

        assert!(state.restore_from_maximize());
        assert!(state.open);
        assert!(!state.maximized);

        state.open_tab(PanelTab::Agent);
        assert_eq!(state.width, RIGHT_PANEL_AGENT_WIDTH);

        state.set_width(310.0);
        assert!(state.user_resized);
        state.open_tab(PanelTab::Agent);
        assert_eq!(state.width, 310.0);
        state.set_width(100.0);
        assert_eq!(state.width, 280.0);
        state.set_width(700.0);
        assert_eq!(state.width, 520.0);
        state.set_width(360.0);
        assert_eq!(state.width, 360.0);

        state.toggle_maximize();
        state.close();
        assert!(!state.open);
        assert!(!state.maximized);
        assert_eq!(state.last_presentation, PanelPresentation::Closed);
    }

    #[test]
    fn note_dot_lights_up_on_canonical_url_or_pin_and_enforces_private_window_consent() {
        let dir = tempfile::tempdir().unwrap();
        let store = NotesStore::new(dir.path().join("notes"));

        let raw_url = "https://github.com/omarchy/shell/pull/482?utm_source=email#diff-1";
        let clean_variant = "https://github.com/omarchy/shell/pull/482";

        assert!(!page_has_note(&store, raw_url, None));
        let key = resolve_active_note_key(NoteScope::Page, raw_url, None, "shell").unwrap();

        let err = save_note_with_privacy_guard(&store, &key, "secret draft", true, false)
            .expect_err("private write without consent must fail");
        assert!(matches!(err, NotesError::PrivateWriteRequiresConsent));
        assert!(!page_has_note(&store, clean_variant, None));

        save_note_with_privacy_guard(&store, &key, "- check EDID serial fallback\n", true, true)
            .expect("explicit consent write succeeds");
        assert!(page_has_note(&store, raw_url, None));
        assert!(page_has_note(&store, clean_variant, None));

        let mut ulids = UlidGenerator::default();
        let pin_id = PinId::from_ulid(ulids.generate(1_700_000_000_000));
        let pin_key = resolve_active_note_key(
            NoteScope::Page,
            "https://github.com/omarchy/shell",
            Some(pin_id),
            "shell",
        )
        .unwrap();
        save_note_with_privacy_guard(&store, &pin_key, "Pin checklist", false, false).unwrap();
        assert!(page_has_note(
            &store,
            "https://github.com/omarchy/shell/issues/999",
            Some(pin_id)
        ));
    }

    #[test]
    fn saved_bookmarks_extract_path_chips_and_filter_instantly() {
        let mut ulids = UlidGenerator::default();
        let pid = ProfileId::from_ulid(ulids.generate(1_700_000_000_000));
        let hlc = HlcTimestamp::new(1_700_000_000_000, 0, "local").unwrap();
        let bookmarks = vec![
            BookmarkRecord {
                id: ulids.generate(1_700_000_000_001),
                profile_id: pid,
                url: "https://wayland.freedesktop.org/".into(),
                canonical_url: "https://wayland.freedesktop.org/".into(),
                title: "Wayland Docs".into(),
                path_tags: "dev/wayland, graphics".into(),
                sort_key: "0001".into(),
                created_at_ms: 1,
                hlc_ts: hlc.clone(),
                deleted_at: None,
            },
            BookmarkRecord {
                id: ulids.generate(1_700_000_000_002),
                profile_id: pid,
                url: "https://doc.rust-lang.org/".into(),
                canonical_url: "https://doc.rust-lang.org/".into(),
                title: "Rust Reference".into(),
                path_tags: "rust".into(),
                sort_key: "0002".into(),
                created_at_ms: 2,
                hlc_ts: hlc,
                deleted_at: None,
            },
        ];

        assert_eq!(
            extract_bookmark_path_chips(&bookmarks),
            vec!["dev/wayland", "graphics", "rust"]
        );
        assert_eq!(filter_bookmarks(&bookmarks, "rust", None).len(), 1);
        assert_eq!(
            filter_bookmarks(&bookmarks, "", Some("dev/wayland")).len(),
            1
        );
    }

    #[test]
    fn right_panel_t3_tiles_order_history_and_downloads_as_separate_surfaces() {
        let mut state = RightPanelState::default();
        assert_eq!(
            state.ordered_surfaces(),
            vec![
                RightPanelSurface::Tab(PanelTab::About),
                RightPanelSurface::Tab(PanelTab::Note),
                RightPanelSurface::Tab(PanelTab::Read),
                RightPanelSurface::Tab(PanelTab::Saved),
                RightPanelSurface::History,
                RightPanelSurface::Downloads,
                RightPanelSurface::Tab(PanelTab::Agent),
            ]
        );
        assert!(!state.is_downloads_open());

        state.open_downloads();
        assert!(state.open);
        assert_eq!(state.active_surface, RightPanelSurface::Downloads);
        assert!(state.is_downloads_open());

        state.select_surface(RightPanelSurface::History);
        assert!(!state.is_downloads_open());
        assert_eq!(state.active_surface, RightPanelSurface::History);

        state.select_surface(RightPanelSurface::Tab(PanelTab::Note));
        assert_eq!(state.active_tab, PanelTab::Note);
        assert_eq!(state.active_surface, RightPanelSurface::Tab(PanelTab::Note));
    }

    #[test]
    fn drag_resize_coalescer_quantizes_to_8px_throttles_to_15hz_and_flushes_exact_final() {
        let mut coalescer = DragResizeCoalescer::default();
        let t0 = Instant::now();

        let mut emitted = Vec::new();
        for step in 0..37 {
            let bounds = PageBounds::new(232.0, 30.0, 900.0 - step as f32, 800.0);
            let now = t0 + Duration::from_millis(step * 8);
            if let Some(q) = coalescer.on_drag_measure(bounds, 2.0, now) {
                assert_eq!(q.width as i32 % 8, 0);
                emitted.push(q.width);
            }
        }
        assert!(
            emitted.len() <= 5,
            "expected <= 5 coalesced resizes, got {}",
            emitted.len()
        );
        assert!(coalescer.has_pending());

        let final_bounds = PageBounds::new(232.0, 30.0, 861.0, 800.0);
        let _ = coalescer.on_drag_measure(final_bounds, 2.0, t0 + Duration::from_millis(292));
        let (flushed, scale) = coalescer.finish_drag().expect("exact final flush");
        assert_eq!(flushed, final_bounds);
        assert_eq!(scale, 2.0);
        assert!(!coalescer.has_pending());
    }
}

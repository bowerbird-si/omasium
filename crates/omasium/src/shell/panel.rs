//! T3-Style 5-Tab Right Panel (`About · Note · Read · Saved · Agent` +
//! Maximize / Restore `Ctrl+Alt+E`, `Fable 5.2`, `docs/right-panel.md`).
//!
//! Spatial & behavioral invariants:
//! - **0 px horizontal right chrome when closed.**
//! - Resizable width (`280–520 px`, default `300 px`) via left-edge drag handle.
//! - Docks cleanly when remaining page width `>= 720 px` (`>= 560 px/pane` in 2-pane split)
//!   with 32 px hysteresis; overlays cleanly on narrow tiles with 0 px CEF reflow.
//! - `Ctrl+Alt+E` expands active surface across full content width beside left rail
//!   and restores cleanly back to drawer width.
//! - Tab bar uses crisp `2 px` `accent` bottom underline on `foreground` (no low-contrast
//!   accent-on-selection pills), joined segments use `foreground` on `selection` with no
//!   accent border, and `Read`/`Saved` render flat borderless rows in drawer mode and a
//!   responsive `max_w(1100)` grid when Maximized.

use std::collections::BTreeSet;
use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use gpui::{
    AnyElement, Context, Entity, FocusHandle, FontWeight, MouseButton, MouseDownEvent, Role,
    SharedString, div, prelude::*, px, rgb, rgba,
};
use gpui_base::input::{Input as FilterInput, InputState, Textarea, TextareaState};
use omasium::geometry::{PageGeometry, PopupPlacement};
use omasium::pointer::CursorKind;
use omasium_config::{PanelConfig, PanelDockMode, PanelTab, ShieldMode as ConfigShieldMode};
use omasium_core::PinId;
use omasium_extract::{Confidence, DocumentAst, HeadingOutlineEntry};
use omasium_notes::{NoteAccessContext, NoteDocument, NoteKey, NoteScope, NotesError, NotesStore};
use omasium_store::{BookmarkRecord, ReadingItemRecord, ReadingStatus, ShieldMode};
use omasium_vault::registrable_domain_for_host;

use crate::{Shell, Theme};

use super::agent_tab::{AgentTabController, render_agent_tab};
use super::cef_engine::ViewShieldSnapshot;
use super::icons::{Icon, icon_svg, keybind_tooltip, render_site_favicon};
use super::layout::{
    PanelPresentation, RIGHT_PANEL_AGENT_WIDTH, RIGHT_PANEL_WIDTH, clamp_right_panel_width,
};
use super::origin::{
    OriginSecurity, canonical_url, classify_origin, host_from_url, tab_display_label,
};
use super::reader_view::{parse_markdown_to_extract_result, render_document_ast_blocks};
use super::shortcuts::catalog_action_summary;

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

/// Pure, testable window-level state for the T3-style 5-tab Right Panel.
#[derive(Clone, Debug)]
pub struct RightPanelState {
    pub open: bool,
    pub active_tab: PanelTab,
    pub tabs: Vec<PanelTab>,
    pub width: f32,
    pub user_resized: bool,
    pub maximized: bool,
    pub dock_mode: PanelDockMode,
    /// Last settled presentation for 32 px dock/overlay hysteresis.
    pub last_presentation: PanelPresentation,
    /// Active drag-resize state `(start_window_x, start_panel_width)`.
    pub resize_drag: Option<(f32, f32)>,
    /// Collapsed-by-default raw engine diagnostics disclosure in drawer `About` tab.
    pub engine_diagnostics_expanded: bool,
    // Note tab state (`BWB-1520`)
    pub note_scope: NoteScope,
    pub note_current_key: Option<NoteKey>,
    pub note_current_path: Option<PathBuf>,
    pub note_last_mtime_ms: Option<u64>,
    pub note_dirty: bool,
    /// Cached parsed Markdown AST for the Maximized 50/50 split Note preview (rebuilt only on edit).
    pub note_preview_cache: Option<(String, Arc<DocumentAst>)>,
    /// True when the user edits/saves a note inside a Private window prior to explicit consent.
    pub note_pending_private_consent: bool,
    pub note_status_message: Option<String>,
    // Read tab state
    pub read_status_filter: Option<ReadingStatus>,
    // Saved tab state
    pub saved_tag_filter: Option<String>,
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
            tabs,
            width: clamp_right_panel_width(cfg.width as f32),
            user_resized: (cfg.width as f32 - RIGHT_PANEL_WIDTH).abs() > f32::EPSILON,
            maximized: false,
            dock_mode: cfg.dock,
            last_presentation: PanelPresentation::Closed,
            resize_drag: None,
            engine_diagnostics_expanded: false,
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
        }
    }

    pub fn apply_config(&mut self, cfg: &PanelConfig) {
        self.tabs = sanitize_panel_tabs(&cfg.tabs);
        if !self.tabs.contains(&self.active_tab) {
            self.active_tab = self.tabs.first().copied().unwrap_or(PanelTab::About);
        }
        self.dock_mode = cfg.dock;
        if self.resize_drag.is_none() {
            self.width = clamp_right_panel_width(cfg.width as f32);
        }
    }

    /// Re-parse and cache the Markdown AST only when the note body actually changes.
    pub fn update_note_preview_cache(&mut self, text: &str, title: &str, url: Option<&str>) {
        if let Some((ref cached_text, _)) = self.note_preview_cache
            && cached_text == text
        {
            return;
        }
        let parsed = parse_markdown_to_extract_result(text, title, url);
        self.note_preview_cache = Some((text.to_owned(), Arc::new(parsed.document)));
    }

    /// Toggle Right Panel visibility (`Ctrl+Alt+B` / `Ctrl+Shift+.`), remembering last active tab.
    pub fn toggle(&mut self) -> bool {
        self.open = !self.open;
        if !self.open {
            self.maximized = false;
            self.last_presentation = PanelPresentation::Closed;
        }
        self.open
    }

    /// Close Right Panel cleanly (0 px horizontal right chrome).
    pub fn close(&mut self) {
        self.open = false;
        self.maximized = false;
        self.resize_drag = None;
        self.last_presentation = PanelPresentation::Closed;
    }

    /// Open Right Panel directly to `tab` (enabling `tab` even if user trimmed `panel.tabs`).
    pub fn open_tab(&mut self, tab: PanelTab) {
        self.open = true;
        self.active_tab = tab;
        if tab == PanelTab::Agent && !self.user_resized && self.width < RIGHT_PANEL_AGENT_WIDTH {
            self.width = clamp_right_panel_width(RIGHT_PANEL_AGENT_WIDTH);
        }
    }

    /// Toggle Maximize / Restore (`Ctrl+Alt+E`).
    pub fn toggle_maximize(&mut self) -> bool {
        if !self.open {
            self.open = true;
            self.maximized = true;
        } else {
            self.maximized = !self.maximized;
        }
        self.maximized
    }

    /// Restore from Maximized to drawer width (`Escape` Tier 7). Returns `true` if restored.
    pub fn restore_from_maximize(&mut self) -> bool {
        if self.open && self.maximized {
            self.maximized = false;
            true
        } else {
            false
        }
    }

    /// Set drawer width clamped to `280..=520 px`, recording manual resize preference.
    pub fn set_width(&mut self, width: f32) {
        self.width = clamp_right_panel_width(width);
        self.user_resized = true;
    }

    /// Update the settled presentation used for 32 px hysteresis.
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

/// Resolve the Page-scoped [`NoteKey`] for a tab (pin ID wins over cleaned canonical URL).
#[must_use]
pub fn resolve_page_note_key(raw_url: &str, pin_id: Option<PinId>) -> Option<NoteKey> {
    NoteKey::for_page_or_pin(raw_url, pin_id).ok()
}

/// Resolve the active [`NoteKey`] for `scope` (`Page` or `Workspace`).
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

/// Lightweight check driving the subtle **`•` accent dot on top-right Right Panel toggle**.
#[must_use]
pub fn page_has_note(notes_store: &NotesStore, raw_url: &str, pin_id: Option<PinId>) -> bool {
    let Some(key) = resolve_page_note_key(raw_url, pin_id) else {
        return false;
    };
    notes_store.has_note(&key)
}

/// Write an owner-only note enforcing strict Private-window explicit consent (`BWB-1522`).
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

/// Spawn the user's configured `$VISUAL` / `$EDITOR` on the underlying `.md` note file.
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

/// Extract sorted unique flattened path chips (`dev/wayland`, `rust/gpui`) from bookmarks.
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

/// Filter flat saved bookmarks by optional instant search query and selected path chip.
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
                let has_tag = bm
                    .path_tags
                    .split([',', ';', ' '])
                    .any(|p| p.trim().trim_matches('/').eq_ignore_ascii_case(tag));
                if !has_tag {
                    return false;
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

/// Reader Mode outline & extraction diagnostics shown first in `About` when active.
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
    pub can_go_back: bool,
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
    pub reader_outline: Option<ReaderOutlineSummary>,
    pub reading_items: Vec<ReadingItemRecord>,
    pub bookmarks: Vec<BookmarkRecord>,
    pub note_text: String,
    pub saved_query: String,
}

/// Convert `omasium-config`'s `ShieldMode` to `omasium-store`'s `ShieldMode`.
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

fn meta_row(label: &'static str, value: String, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap(px(10.))
        .py(px(3.))
        .child(
            div()
                .flex_none()
                .w(px(84.))
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.foreground))
                .child(value),
        )
        .into_any_element()
}

/// Render the full 5-tab T3-style Right Panel (`About · Note · Read · Saved · Agent`
/// + Maximize / Restore + Close + resize handle).
#[allow(clippy::too_many_arguments)]
pub fn render_right_panel(
    shell: &Shell,
    info: RightPanelInfo,
    panel: &RightPanelState,
    presentation: PanelPresentation,
    effective_width: f32,
    panel_focus: &FocusHandle,
    note_textarea: &Entity<TextareaState>,
    saved_filter: &Entity<InputState>,
    zap_selector_input: &Entity<InputState>,
    agent: &AgentTabController,
    agent_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let is_overlay = presentation == PanelPresentation::Overlay;
    let is_maximized = presentation == PanelPresentation::Maximized;
    let active_tab = panel.active_tab;
    let tabs = panel.tabs.clone();
    let focus_handle = panel_focus.clone();
    let hover_bg = theme.hover_fill();

    // Header: crisp `2 px` `accent` underline on `foreground` active tab resting on hairline.
    let header = div()
        .flex_none()
        .px(px(10.))
        .pt(px(6.))
        .border_b_1()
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
                .gap(px(12.))
                .children(tabs.into_iter().enumerate().map(|(idx, tab)| {
                    let is_active = tab == active_tab;
                    let label = panel_tab_label(tab);
                    div()
                        .id(("panel-tab", idx))
                        .role(Role::Button)
                        .aria_label(format!("{label} tab"))
                        .cursor_pointer()
                        .pb(px(7.))
                        .border_b_2()
                        .border_color(if is_active {
                            rgb(theme.accent)
                        } else {
                            rgba(0x00000000)
                        })
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(if is_active {
                            theme.foreground
                        } else {
                            theme.muted
                        }))
                        .when(is_active, |el| el.font_weight(FontWeight::SEMIBOLD))
                        .hover(|s| s.text_color(rgb(theme.foreground)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_right_panel_tab(tab, window, cx);
                        }))
                        .child(label)
                })),
        )
        .child(
            div()
                .flex_none()
                .pb(px(5.))
                .flex()
                .items_center()
                .gap(px(2.))
                .child(
                    div()
                        .id("right-panel-maximize")
                        .role(Role::Button)
                        .aria_label(if is_maximized {
                            catalog_action_summary("panel.restore").unwrap_or("Restore right panel")
                        } else {
                            catalog_action_summary("panel.maximize")
                                .unwrap_or("Maximize right panel")
                        })
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(px(4.))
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
                        .aria_label(
                            catalog_action_summary("panel.toggle").unwrap_or("Close right panel"),
                        )
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(px(4.))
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
                ),
        );

    let body: AnyElement = match active_tab {
        PanelTab::About => {
            render_about_tab(info, panel, is_maximized, zap_selector_input, theme, cx)
        }
        PanelTab::Note => render_note_tab(info, panel, is_maximized, note_textarea, theme, cx),
        PanelTab::Read => render_read_tab(info, panel, is_maximized, theme, cx),
        PanelTab::Saved => {
            render_saved_tab(shell, info, panel, is_maximized, saved_filter, theme, cx)
        }
        PanelTab::Agent => render_agent_tab(agent, agent_focus, theme, cx),
    };

    let drawer_content = div()
        .flex_1()
        .min_w_0()
        .h_full()
        .flex()
        .flex_col()
        .child(header)
        .child(body);

    // Drop stray 1 px accent left edge when Maximized — use subtle border / hairline!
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
            // Left-edge drag resize handle (`280..=520 px`).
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

fn render_about_tab(
    info: RightPanelInfo,
    panel: &RightPanelState,
    is_maximized: bool,
    zap_selector_input: &Entity<InputState>,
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
    let etld1 = {
        let candidate = registrable_domain_for_host(&host);
        if candidate.is_empty() {
            host.clone()
        } else {
            candidate
        }
    };
    let hover_bg = theme.hover_fill();

    // Group 1: joined Back | Forward | Reload
    let nav_seg_btn =
        |id: &'static str,
         icon: Icon,
         label: &'static str,
         shortcut: &'static str,
         enabled: bool,
         on_click: fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>)| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .flex_1()
                .h(px(26.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(4.))
                .when(enabled, |btn| {
                    btn.cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .tooltip(keybind_tooltip(label, Some(shortcut), theme))
                        .on_click(
                            cx.listener(move |this, _, window, cx| on_click(this, window, cx)),
                        )
                })
                .child(icon_svg(
                    icon,
                    14.,
                    if enabled {
                        theme.foreground
                    } else {
                        theme.border
                    },
                ))
        };

    // Group 2: quiet ghost buttons Save · Pin · Reader · Copy URL
    let ghost_btn =
        |id: &'static str,
         icon: Icon,
         label: &'static str,
         shortcut: Option<&'static str>,
         enabled: bool,
         active: bool,
         on_click: fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>)| {
            let color = if !enabled {
                theme.border
            } else if active {
                theme.accent
            } else {
                theme.muted
            };
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .h(px(26.))
                .px(px(7.))
                .rounded(px(5.))
                .when(active, |b| b.bg(rgb(theme.selection)))
                .flex()
                .items_center()
                .gap(px(5.))
                .text_size(px(theme.text_meta()))
                .text_color(rgb(if !enabled {
                    theme.border
                } else if active {
                    theme.foreground
                } else {
                    theme.muted
                }))
                .when(enabled, |btn| {
                    btn.cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                        .tooltip(keybind_tooltip(label, shortcut, theme))
                        .on_click(
                            cx.listener(move |this, _, window, cx| on_click(this, window, cx)),
                        )
                })
                .child(icon_svg(icon, 13., color))
                .child(label)
        };

    // Context-shaped section: when active tab is in Reader Mode, show quiet Outline FIRST!
    let reader_section: Option<AnyElement> = info.reader_outline.as_ref().map(|outline| {
        let headings = outline.headings.clone();
        let selected = outline.selected_heading;
        let summary_line = humanize_reader_summary(outline);

        div()
            .pb(px(12.))
            .border_b_1()
            .border_color(rgb(theme.hairline))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .child("Outline"),
                    )
                    .child(
                        div()
                            .font_family(theme.font_mono.clone())
                            .text_size(px(10.))
                            .text_color(rgb(theme.muted))
                            .child(format!("{} sections", headings.len())),
                    ),
            )
            .map(|col| {
                if headings.is_empty() {
                    col.child(
                        div()
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .child("No section headings."),
                    )
                } else {
                    col.child(div().flex().flex_col().gap(px(1.)).children(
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
                                .rounded(px(4.))
                                .when(is_sel, |el| el.bg(rgb(theme.selection)))
                                .text_size(px(theme.text_meta()))
                                .when(is_sel, |t| t.font_weight(FontWeight::MEDIUM))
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
                    .pt(px(4.))
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .child(summary_line),
            )
            .into_any_element()
    });

    // Quiet Shield UI (`docs/shield.md` §3): exact doc order `Standard | Strict | Off`,
    // showing muted `"Not applicable"` on `omasium://` internal pages.
    let shield_section: AnyElement = if is_internal_page {
        div()
            .py(px(10.))
            .border_t_1()
            .border_color(rgb(theme.hairline))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(theme.text_meta()))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme.muted))
                    .child("Shield"),
            )
            .child(
                div()
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .child("Not applicable"),
            )
            .into_any_element()
    } else {
        let mode = info.shield_mode;
        let blocked_count = info.shield_snapshot.as_ref().map_or(0, |s| s.blocked_count);
        let lowered = info
            .shield_snapshot
            .as_ref()
            .map_or(mode == ShieldMode::Off, |s| s.show_lowered_indicator);
        let recent_blocks: Vec<_> = info
            .shield_snapshot
            .as_ref()
            .map(|s| {
                let mut dedup_seen = BTreeSet::new();
                s.recent_blocks
                    .iter()
                    .rev()
                    .filter(|e| dedup_seen.insert(e.host.clone()))
                    .take(12)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        // Joined segment: foreground on selection, ZERO accent border.
        let mode_seg = |id: &'static str, target: ShieldMode, label: &'static str| {
            let active = mode == target;
            div()
                .id(id)
                .role(Role::Button)
                .cursor_pointer()
                .flex_1()
                .py(px(4.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .when(active, |el| el.bg(rgb(theme.selection)))
                .text_size(px(theme.text_meta()))
                .when(active, |t| t.font_weight(FontWeight::MEDIUM))
                .text_color(rgb(if active {
                    theme.foreground
                } else {
                    theme.muted
                }))
                .hover(|s| s.text_color(rgb(theme.foreground)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_active_shield_mode(target, window, cx);
                }))
                .child(label)
        };

        div()
            .pt(px(10.))
            .border_t_1()
            .border_color(rgb(theme.hairline))
            .flex()
            .flex_col()
            .gap(px(8.))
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
                                    .child(format!("Shield · {blocked_count} blocked")),
                            )
                            .when(lowered, |row| {
                                row.child(
                                    div()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(3.))
                                        .bg(rgb(theme.wash))
                                        .text_size(px(10.))
                                        .text_color(rgb(theme.warning))
                                        .child("Lowered"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("shield-refresh-log")
                            .role(Role::Button)
                            .aria_label("Refresh Shield log")
                            .cursor_pointer()
                            .w(px(22.))
                            .h(px(22.))
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .tooltip(keybind_tooltip("Refresh Shield log", None, theme))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.query_active_shield_log(cx);
                            }))
                            .child(icon_svg(Icon::Reload, 12., theme.muted)),
                    ),
            )
            // Exact doc order: `Standard | Strict | Off`
            .child(
                div()
                    .w_full()
                    .p(px(2.))
                    .rounded(px(6.))
                    .bg(rgb(theme.background))
                    .border_1()
                    .border_color(rgb(theme.hairline))
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(mode_seg(
                        "shield-mode-standard",
                        ShieldMode::Standard,
                        "Standard",
                    ))
                    .child(mode_seg("shield-mode-strict", ShieldMode::Strict, "Strict"))
                    .child(mode_seg("shield-mode-off", ShieldMode::Off, "Off")),
            )
            // Element Zapper (`host##selector` persisted to `custom-filters.txt`)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(rgb(theme.background))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .child(FilterInput::new(zap_selector_input)),
                    )
                    .child(
                        div()
                            .id("shield-zap-apply")
                            .role(Role::Button)
                            .aria_label("Zap CSS selector")
                            .cursor_pointer()
                            .px(px(7.))
                            .py(px(3.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.foreground))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .tooltip(keybind_tooltip(
                                "Hide CSS selector on this site",
                                None,
                                theme,
                            ))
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
                            .px(px(6.))
                            .py(px(3.))
                            .rounded(px(4.))
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                            .tooltip(keybind_tooltip("Undo last zap", None, theme))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.undo_zap_on_active(window, cx);
                            }))
                            .child("Undo"),
                    ),
            )
            // Recent blocked hosts log with 1-click "Allow on this site"
            .when(!recent_blocks.is_empty(), |col| {
                col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgb(theme.muted))
                                .child("Recent blocked hosts"),
                        )
                        .children(recent_blocks.into_iter().enumerate().map(|(idx, entry)| {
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
                                .rounded(px(4.))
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
                                        .aria_label(format!("Allow {blocked_host} on this site"))
                                        .flex_none()
                                        .cursor_pointer()
                                        .px(px(6.))
                                        .py(px(2.))
                                        .rounded(px(4.))
                                        .text_size(px(10.))
                                        .text_color(rgb(theme.accent))
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.allow_shield_host_on_active(
                                                blocked_host.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child("Allow"),
                                )
                        })),
                )
            })
            .into_any_element()
    };

    // Header title + muted `host · security` subtitle (NO `"· Docked"`!)
    let subtitle_host = if host.is_empty() {
        origin.host.clone()
    } else {
        host.clone()
    };
    let subtitle = format!("{subtitle_host} · {}", origin.security_label());

    let actions_block = div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .max_h(px(42.))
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
                        .child(subtitle),
                ),
        )
        // Action Group 1: joined Back | Forward | Reload
        .child(
            div()
                .w_full()
                .p(px(2.))
                .rounded(px(6.))
                .bg(rgb(theme.background))
                .border_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .gap(px(2.))
                .child(nav_seg_btn(
                    "panel-back",
                    Icon::ArrowLeft,
                    "Back",
                    "Alt ←",
                    info.can_go_back,
                    |this, window, cx| this.navigate_back(window, cx),
                ))
                .child(div().w(px(1.)).h(px(14.)).bg(rgb(theme.hairline)))
                .child(nav_seg_btn(
                    "panel-forward",
                    Icon::ArrowRight,
                    "Forward",
                    "Alt →",
                    info.can_go_forward,
                    |this, window, cx| this.navigate_forward(window, cx),
                ))
                .child(div().w(px(1.)).h(px(14.)).bg(rgb(theme.hairline)))
                .child(nav_seg_btn(
                    "panel-reload",
                    Icon::Reload,
                    "Reload",
                    "Ctrl R",
                    true,
                    |this, window, cx| this.reload_active_tab(window, cx),
                )),
        )
        // Action Group 2: quiet ghost buttons Save · Pin · Reader · Copy URL
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .child(ghost_btn(
                    "panel-save",
                    if info.is_bookmarked {
                        Icon::BookmarkFilled
                    } else {
                        Icon::Bookmark
                    },
                    if info.is_bookmarked { "Saved" } else { "Save" },
                    Some("Ctrl D"),
                    true,
                    info.is_bookmarked,
                    |this, _, cx| this.toggle_bookmark_active(cx),
                ))
                .child(ghost_btn(
                    "panel-pin",
                    Icon::Pin,
                    if info.is_pinned { "Unpin" } else { "Pin" },
                    None,
                    true,
                    info.is_pinned,
                    |this, _, cx| this.toggle_pin_active(cx),
                ))
                .child(ghost_btn(
                    "panel-reader",
                    Icon::Reader,
                    if info.reader_outline.is_some() {
                        "Live page"
                    } else {
                        "Reader"
                    },
                    Some("Ctrl Alt R"),
                    true,
                    info.reader_outline.is_some(),
                    |this, window, cx| this.toggle_reader_mode(window, cx),
                ))
                .child(ghost_btn(
                    "panel-copy-url",
                    Icon::Copy,
                    "Copy URL",
                    Some("Ctrl ⇧ C"),
                    !info.url.is_empty(),
                    false,
                    |this, _, cx| this.copy_active_address(cx),
                )),
        )
        .child(shield_section);

    // 2-column grouped metadata (`Page · Session · Site`) + collapsed `Engine ▸` disclosure!
    let mut engine_rows: Vec<(&'static str, String)> = vec![
        ("Pipeline", info.frame_info),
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

    let show_engine = is_maximized || panel.engine_diagnostics_expanded;

    let metadata_list = div()
        .flex()
        .flex_col()
        .gap(px(10.))
        // Page group
        .child(
            div()
                .pt(px(10.))
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(meta_row(
                    "Security",
                    origin.security_label().to_owned(),
                    theme,
                ))
                .child(meta_row(
                    "Address",
                    if canon.is_empty() {
                        "Uncommitted".into()
                    } else {
                        canon.clone()
                    },
                    theme,
                )),
        )
        // Session group
        .child(
            div()
                .pt(px(10.))
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(meta_row("Workspace", info.workspace.clone(), theme))
                .child(meta_row(
                    "Profile",
                    if info.is_private {
                        format!("{} (Private)", info.profile)
                    } else {
                        info.profile.clone()
                    },
                    theme,
                )),
        )
        // Site group
        .child(
            div()
                .pt(px(10.))
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(meta_row(
                    "Site",
                    if etld1.is_empty() {
                        "Local".into()
                    } else {
                        etld1
                    },
                    theme,
                ))
                .child(meta_row("Vault", info.vault_backend_label.clone(), theme))
                .child(meta_row(
                    "Shortcuts",
                    info.site_passthrough_summary.clone(),
                    theme,
                )),
        )
        // Engine diagnostics disclosure (collapsed by default in drawer, expanded in Maximized!)
        .child(
            div()
                .pt(px(10.))
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .id("about-engine-disclosure")
                        .role(Role::Button)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.muted))
                        .hover(|s| s.text_color(rgb(theme.foreground)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_about_engine_diagnostics(cx);
                        }))
                        .child(icon_svg(
                            if show_engine {
                                Icon::ChevronDown
                            } else {
                                Icon::ChevronRight
                            },
                            12.,
                            theme.muted,
                        ))
                        .child("Engine"),
                )
                .when(show_engine, |el| {
                    el.children(
                        engine_rows
                            .into_iter()
                            .map(|(label, val)| meta_row(label, val, theme)),
                    )
                }),
        );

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
                    .max_w(px(1060.))
                    .flex()
                    .flex_row()
                    .gap(px(28.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(14.))
                            .when_some(reader_section, |col, sec| col.child(sec))
                            .child(actions_block),
                    )
                    .child(div().flex_1().min_w_0().child(metadata_list)),
            )
            .into_any_element()
    } else {
        div()
            .id("right-panel-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .when_some(reader_section, |col, sec| col.child(sec))
            .child(actions_block)
            .child(metadata_list)
            .into_any_element()
    }
}

fn render_note_tab(
    info: RightPanelInfo,
    panel: &RightPanelState,
    is_maximized: bool,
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
        .unwrap_or_else(|| "Unbound".to_owned());
    let hover_bg = theme.hover_fill();

    // Joined `Page | Workspace` segment (`foreground` on `selection`, NO accent border).
    let scope_seg = |id: &'static str, target: NoteScope, label: &'static str| {
        let active = scope == target;
        div()
            .id(id)
            .role(Role::Button)
            .cursor_pointer()
            .px(px(9.))
            .py(px(3.))
            .rounded(px(4.))
            .when(active, |el| el.bg(rgb(theme.selection)))
            .text_size(px(theme.text_meta()))
            .when(active, |t| t.font_weight(FontWeight::MEDIUM))
            .text_color(rgb(if active {
                theme.foreground
            } else {
                theme.muted
            }))
            .hover(|s| s.text_color(rgb(theme.foreground)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.set_note_scope(target, window, cx);
            }))
            .child(label)
    };

    // Hide Save / Reload / $EDITOR when unbound so the toolbar stays calm & honest.
    let toolbar = div()
        .flex_none()
        .px(px(10.))
        .py(px(6.))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(
            div()
                .p(px(2.))
                .rounded(px(6.))
                .bg(rgb(theme.background))
                .border_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .gap(px(2.))
                .child(scope_seg("note-scope-page", NoteScope::Page, "Page"))
                .child(scope_seg(
                    "note-scope-workspace",
                    NoteScope::Workspace,
                    "Workspace",
                )),
        )
        .when(has_valid_key, |bar| {
            bar.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .id("note-save-btn")
                            .role(Role::Button)
                            .aria_label("Save note")
                            .cursor_pointer()
                            .h(px(22.))
                            .px(px(8.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(rgb(if panel.note_dirty {
                                theme.accent
                            } else {
                                theme.hairline
                            }))
                            .flex()
                            .items_center()
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(if panel.note_dirty {
                                theme.accent
                            } else {
                                theme.muted
                            }))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .tooltip(keybind_tooltip("Save note", None, theme))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_active_note(false, cx);
                            }))
                            .child("Save"),
                    )
                    .child(
                        div()
                            .id("note-reload-btn")
                            .role(Role::Button)
                            .aria_label("Reload note from disk")
                            .cursor_pointer()
                            .w(px(22.))
                            .h(px(22.))
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .tooltip(keybind_tooltip("Reload from disk", None, theme))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.reload_active_note_from_disk(window, cx);
                            }))
                            .child(icon_svg(Icon::Reload, 13., theme.muted)),
                    )
                    .child(
                        div()
                            .id("note-open-editor")
                            .role(Role::Button)
                            .aria_label("Open in $EDITOR")
                            .cursor_pointer()
                            .h(px(22.))
                            .px(px(7.))
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                            .tooltip(keybind_tooltip("Open in $EDITOR", None, theme))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_active_note_in_editor(cx);
                            }))
                            .child("$EDITOR")
                            .child(icon_svg(Icon::ExternalLink, 12., theme.muted)),
                    ),
            )
        });

    let private_consent_banner: Option<AnyElement> =
        panel.note_pending_private_consent.then(|| {
            div()
                .id("note-private-consent-banner")
                .flex_none()
                .m(px(10.))
                .p(px(10.))
                .rounded(px(6.))
                .bg(rgb(theme.background))
                .border_1()
                .border_color(rgb(theme.warning))
                .flex()
                .flex_col()
                .gap(px(6.))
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
                                .px(px(9.))
                                .py(px(4.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(rgb(theme.accent))
                                .text_color(rgb(theme.accent))
                                .font_weight(FontWeight::MEDIUM)
                                .text_size(px(theme.text_meta()))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_active_note(true, cx);
                                }))
                                .child("Save to disk"),
                        )
                        .child(
                            div()
                                .id("note-private-cancel")
                                .role(Role::Button)
                                .cursor_pointer()
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(4.))
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .hover(move |s| {
                                    s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground))
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dismiss_note_private_consent(cx);
                                }))
                                .child("Keep unsaved"),
                        ),
                )
                .into_any_element()
        });

    let editor_area: AnyElement = if !has_valid_key {
        // Concise centered unbound empty state (`max_w(240)`), primary 1 px accent border button + ghost button.
        div()
            .flex_1()
            .min_h_0()
            .p(px(16.))
            .bg(rgb(theme.background))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(240.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(12.))
                    .child(icon_svg(Icon::Note, 20., theme.muted))
                    .child(
                        div()
                            .text_size(px(theme.text_ui()))
                            .text_color(rgb(theme.muted))
                            .child("Page notes attach to web URLs or pinned tabs."),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .id("note-switch-ws")
                                    .role(Role::Button)
                                    .cursor_pointer()
                                    .w_full()
                                    .py(px(6.))
                                    .rounded(px(5.))
                                    .border_1()
                                    .border_color(rgb(theme.accent))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(theme.text_meta()))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.accent))
                                    .hover(move |s| s.bg(rgb(hover_bg)))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.set_note_scope(NoteScope::Workspace, window, cx);
                                    }))
                                    .child("Use workspace note"),
                            )
                            .child(
                                div()
                                    .id("note-pin-tab")
                                    .role(Role::Button)
                                    .cursor_pointer()
                                    .w_full()
                                    .py(px(6.))
                                    .rounded(px(5.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(theme.muted))
                                    .hover(move |s| {
                                        s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground))
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_pin_active(cx);
                                        this.sync_note_editor_for_active_tab(window, cx);
                                    }))
                                    .child("Pin this tab"),
                            ),
                    ),
            )
            .into_any_element()
    } else if is_maximized {
        // Maximized (`Ctrl+Alt+E`): 50/50 split (`72ch` mono editor + `68ch` cached AST preview, aligned baseline).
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
            .bg(rgb(theme.background))
            .flex()
            .flex_row()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .px(px(32.))
                    .pt(px(28.))
                    .pb(px(24.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(640.)) // ~72ch mono cap
                            .h_full()
                            .font_family(theme.font_mono.clone())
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
                    .px(px(32.))
                    .pt(px(28.))
                    .pb(px(24.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(612.)) // ~68ch prose cap aligned with editor top baseline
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
            .p(px(12.))
            .bg(rgb(theme.background))
            .font_family(theme.font_mono.clone())
            .child(Textarea::new(note_textarea))
            .into_any_element()
    };

    let status_indicator = if !has_valid_key {
        "Unbound".to_owned()
    } else if panel.note_dirty {
        "Edited".to_owned()
    } else {
        "Saved".to_owned()
    };
    let status_color = if panel.note_dirty {
        theme.warning
    } else {
        theme.muted
    };

    let footer = div()
        .flex_none()
        .px(px(10.))
        .py(px(6.))
        .border_t_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .text_size(px(theme.text_meta()))
        .text_color(rgb(theme.muted))
        .child(
            div()
                .truncate()
                .font_family(theme.font_mono.clone())
                .child(format!("{path_label} · {word_count} words")),
        )
        .child(
            div()
                .flex_none()
                .text_color(rgb(status_color))
                .child(status_indicator),
        );

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(toolbar)
        .when_some(private_consent_banner, |col, b| col.child(b))
        .child(editor_area)
        .child(footer)
        .into_any_element()
}

fn render_read_tab(
    info: RightPanelInfo,
    panel: &RightPanelState,
    is_maximized: bool,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let filter = panel.read_status_filter;
    let items: Vec<ReadingItemRecord> = info
        .reading_items
        .into_iter()
        .filter(|item| filter.is_none() || filter == Some(item.status))
        .collect();
    let hover_bg = theme.hover_fill();

    // Text-only filter tabs with `2 px` accent underline on active.
    let filter_tab = |id: &'static str, target: Option<ReadingStatus>, label: &'static str| {
        let active = filter == target;
        div()
            .id(id)
            .role(Role::Button)
            .cursor_pointer()
            .pb(px(5.))
            .border_b_2()
            .border_color(if active {
                rgb(theme.accent)
            } else {
                rgba(0x00000000)
            })
            .text_size(px(theme.text_meta()))
            .when(active, |t| t.font_weight(FontWeight::MEDIUM))
            .text_color(rgb(if active {
                theme.foreground
            } else {
                theme.muted
            }))
            .hover(|s| s.text_color(rgb(theme.foreground)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_read_status_filter(target, cx);
            }))
            .child(label)
    };

    let toolbar = div()
        .flex_none()
        .px(px(12.))
        .pt(px(8.))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(theme.text_ui()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child(format!("Reading List · {}", items.len())),
                )
                .child(
                    div()
                        .id("read-save-current")
                        .role(Role::Button)
                        .cursor_pointer()
                        .h(px(24.))
                        .px(px(8.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(px(theme.text_meta()))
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
                        .child(icon_svg(Icon::Plus, 12., theme.foreground))
                        .child("Save page"),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(filter_tab("read-filter-all", None, "All"))
                .child(filter_tab(
                    "read-filter-unread",
                    Some(ReadingStatus::Unread),
                    "Unread",
                ))
                .child(filter_tab(
                    "read-filter-reading",
                    Some(ReadingStatus::Reading),
                    "Reading",
                ))
                .child(filter_tab(
                    "read-filter-archived",
                    Some(ReadingStatus::Archived),
                    "Archived",
                )),
        );

    let list_body = div()
        .id("read-panel-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .bg(rgb(theme.background))
        .p(px(if is_maximized { 20. } else { 8. }))
        .flex()
        .flex_col()
        .when(is_maximized, |el| el.items_center())
        .child(
            div()
                .w_full()
                .when(is_maximized, |inner| {
                    inner.max_w(px(1100.)).flex().flex_row().flex_wrap().gap(px(12.))
                })
                .when(!is_maximized, |inner| inner.flex().flex_col().gap(px(2.)))
                .map(|el| {
                    if items.is_empty() {
                        el.child(
                            div()
                                .px(px(6.))
                                .py(px(20.))
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child("No saved Reading List articles yet. Press Ctrl Alt D to save a page offline."),
                        )
                    } else {
                        el.children(items.into_iter().enumerate().map(|(idx, item)| {
                            let read_min = ((item.word_count as f32) / 220.0).ceil().max(1.0) as u32;
                            let item_id = item.id;
                            let item_url = item.url.clone();
                            let item_title = item.title.clone();
                            let item_path = item.file_path.clone();
                            let is_unread = item.status == ReadingStatus::Unread;
                            let next_status = if item.status == ReadingStatus::Archived {
                                ReadingStatus::Unread
                            } else {
                                ReadingStatus::Archived
                            };
                            let status_action = if item.status == ReadingStatus::Archived {
                                "Unread"
                            } else {
                                "Archive"
                            };
                            let row_group: SharedString = format!("read-row-{idx}").into();
                            let actions_group = row_group.clone();

                            // Flat borderless rows in drawer, clean hairline grid cards when Maximized!
                            div()
                                .id(("read-item", idx))
                                .group(row_group)
                                .role(Role::Button)
                                .when(is_maximized, |card| {
                                    card.w(px(340.))
                                        .p(px(12.))
                                        .rounded(px(6.))
                                        .bg(rgb(theme.field))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                })
                                .when(!is_maximized, |row| {
                                    row.w_full().px(px(8.)).py(px(7.)).rounded(px(5.))
                                })
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_start()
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
                                        .items_start()
                                        .gap(px(8.))
                                        .child(
                                            // Reserved 5 px unread dot slot
                                            div()
                                                .flex_none()
                                                .mt(px(6.))
                                                .size(px(5.))
                                                .rounded_full()
                                                .when(is_unread, |d| d.bg(rgb(theme.accent))),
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
                                                        .text_color(rgb(theme.foreground))
                                                        .truncate()
                                                        .child(item.title),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(theme.text_meta()))
                                                        .text_color(rgb(theme.muted))
                                                        .truncate()
                                                        .child(format!(
                                                            "{} · {} min",
                                                            item.site, read_min
                                                        )),
                                                ),
                                        ),
                                )
                                // Hover-only `Archive` / `×` in 22 px targets
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(px(2.))
                                        .opacity(0.)
                                        .group_hover(actions_group, |s| s.opacity(1.))
                                        .child(
                                            div()
                                                .id(("read-toggle-status", idx))
                                                .role(Role::Button)
                                                .h(px(22.))
                                                .px(px(6.))
                                                .rounded(px(4.))
                                                .flex()
                                                .items_center()
                                                .text_size(px(theme.text_meta()))
                                                .text_color(rgb(theme.muted))
                                                .hover(move |s| {
                                                    s.bg(rgb(theme.background))
                                                        .text_color(rgb(theme.foreground))
                                                })
                                                .tooltip(keybind_tooltip(status_action, None, theme))
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_reading_item_status(
                                                        item_id,
                                                        next_status,
                                                        cx,
                                                    );
                                                }))
                                                .child(status_action),
                                        )
                                        .child(
                                            div()
                                                .id(("read-delete", idx))
                                                .role(Role::Button)
                                                .aria_label("Delete reading item")
                                                .w(px(22.))
                                                .h(px(22.))
                                                .rounded(px(4.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .hover(|s| s.bg(rgb(theme.background)))
                                                .tooltip(keybind_tooltip("Delete", None, theme))
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.delete_reading_item(item_id, cx);
                                                }))
                                                .child(icon_svg(Icon::Close, 12., theme.muted)),
                                        ),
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
        .child(toolbar)
        .child(list_body)
        .into_any_element()
}

fn render_saved_tab(
    shell: &Shell,
    info: RightPanelInfo,
    panel: &RightPanelState,
    is_maximized: bool,
    saved_filter: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let chips = extract_bookmark_path_chips(&info.bookmarks);
    let selected_tag = panel.saved_tag_filter.clone();
    let filtered: Vec<BookmarkRecord> =
        filter_bookmarks(&info.bookmarks, &info.saved_query, selected_tag.as_deref())
            .into_iter()
            .cloned()
            .collect();
    let hover_bg = theme.hover_fill();

    let toolbar = div()
        .flex_none()
        .px(px(12.))
        .py(px(8.))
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
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(26.))
                        .px(px(7.))
                        .rounded(px(5.))
                        .bg(rgb(theme.background))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(icon_svg(Icon::Search, 13., theme.muted))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(FilterInput::new(saved_filter)),
                        ),
                )
                .child(
                    div()
                        .id("saved-toggle-current")
                        .role(Role::Button)
                        .cursor_pointer()
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(px(5.))
                        .when(info.is_bookmarked, |b| b.bg(rgb(theme.selection)))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(if info.is_bookmarked {
                            theme.foreground
                        } else {
                            theme.muted
                        }))
                        .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                        .tooltip(keybind_tooltip("Save bookmark", Some("Ctrl D"), theme))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_bookmark_active(cx);
                        }))
                        .child(icon_svg(
                            if info.is_bookmarked {
                                Icon::BookmarkFilled
                            } else {
                                Icon::Bookmark
                            },
                            12.,
                            if info.is_bookmarked {
                                theme.accent
                            } else {
                                theme.muted
                            },
                        ))
                        .child(if info.is_bookmarked { "Saved" } else { "Save" }),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(format!("{} saved", filtered.len())),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(
                            div()
                                .id("saved-import-html")
                                .role(Role::Button)
                                .aria_label("Import Netscape Bookmarks HTML")
                                .cursor_pointer()
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .hover(move |s| {
                                    s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground))
                                })
                                .tooltip(keybind_tooltip("Import Netscape HTML", None, theme))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.import_bookmarks_html_default(window, cx);
                                }))
                                .child("Import"),
                        )
                        .child(
                            div()
                                .id("saved-export-html")
                                .role(Role::Button)
                                .aria_label("Export Netscape Bookmarks HTML")
                                .cursor_pointer()
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .hover(move |s| {
                                    s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground))
                                })
                                .tooltip(keybind_tooltip("Export Netscape HTML", None, theme))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.export_bookmarks_html_default(window, cx);
                                }))
                                .child("Export"),
                        ),
                ),
        )
        .when(!chips.is_empty(), |col| {
            // Text-only / muted mono path chip filters (no accent borders)
            col.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .id("saved-chip-all")
                            .role(Role::Button)
                            .cursor_pointer()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .when(selected_tag.is_none(), |el| el.bg(rgb(theme.selection)))
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(if selected_tag.is_none() {
                                theme.foreground
                            } else {
                                theme.muted
                            }))
                            .hover(|s| s.text_color(rgb(theme.foreground)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_saved_tag_filter(None, cx);
                            }))
                            .child("All"),
                    )
                    .children(chips.into_iter().enumerate().map(|(i, chip)| {
                        let active = selected_tag.as_deref() == Some(chip.as_str());
                        let chip_click = chip.clone();
                        div()
                            .id(("saved-chip", i))
                            .role(Role::Button)
                            .cursor_pointer()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .when(active, |el| el.bg(rgb(theme.selection)))
                            .font_family(theme.font_mono.clone())
                            .text_size(px(10.5))
                            .text_color(rgb(if active {
                                theme.foreground
                            } else {
                                theme.muted
                            }))
                            .hover(|s| s.text_color(rgb(theme.foreground)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_saved_tag_filter(Some(chip_click.clone()), cx);
                            }))
                            .child(chip)
                    })),
            )
        });

    let list_body = div()
        .id("saved-panel-list")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .bg(rgb(theme.background))
        .p(px(if is_maximized { 20. } else { 8. }))
        .flex()
        .flex_col()
        .when(is_maximized, |el| el.items_center())
        .child(
            div()
                .w_full()
                .when(is_maximized, |inner| {
                    inner.max_w(px(1100.)).flex().flex_row().flex_wrap().gap(px(12.))
                })
                .when(!is_maximized, |inner| inner.flex().flex_col().gap(px(2.)))
                .map(|el| {
                    if filtered.is_empty() {
                        el.child(
                            div()
                                .px(px(6.))
                                .py(px(20.))
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child("No matching Saved bookmarks. Press Ctrl D on any page to save."),
                        )
                    } else {
                        el.children(filtered.into_iter().enumerate().map(|(idx, bm)| {
                            let bm_id = bm.id;
                            let bm_url = bm.url.clone();
                            let bm_tags = bm.path_tags.clone();
                            let favicon = shell.favicon_for_url(&bm.url).cloned();
                            let row_group: SharedString = format!("saved-row-{idx}").into();
                            let del_group = row_group.clone();
                            let clean_url = super::archive::strip_url_scheme(&bm.canonical_url);

                            div()
                                .id(("saved-row", idx))
                                .group(row_group)
                                .role(Role::Button)
                                .when(is_maximized, |card| {
                                    card.w(px(340.))
                                        .p(px(12.))
                                        .rounded(px(6.))
                                        .bg(rgb(theme.field))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                })
                                .when(!is_maximized, |row| {
                                    row.w_full().px(px(8.)).py(px(7.)).rounded(px(5.))
                                })
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.navigate_to(
                                        super::cef_engine::Page::from_stored_url(&bm_url),
                                        window,
                                        cx,
                                    );
                                }))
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
                                                        .truncate()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_size(px(theme.text_ui()))
                                                        .text_color(rgb(theme.foreground))
                                                        .child(bm.title),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id(("saved-delete", idx))
                                                .role(Role::Button)
                                                .aria_label("Remove bookmark")
                                                .w(px(22.))
                                                .h(px(22.))
                                                .rounded(px(4.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .opacity(0.)
                                                .group_hover(del_group, |s| s.opacity(1.))
                                                .hover(|s| s.bg(rgb(theme.background)))
                                                .tooltip(keybind_tooltip("Remove", None, theme))
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.delete_bookmark_by_id(bm_id, cx);
                                                }))
                                                .child(icon_svg(Icon::Close, 12., theme.muted)),
                                        ),
                                )
                                .child(
                                    div()
                                        .pl(px(24.))
                                        .truncate()
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.muted))
                                        .child(clean_url),
                                )
                                .when(!bm_tags.is_empty(), |card| {
                                    card.child(
                                        div().pl(px(24.)).flex().flex_wrap().gap(px(4.)).children(
                                            bm_tags
                                                .split([',', ';', ' '])
                                                .map(|t| t.trim().trim_matches('/').to_owned())
                                                .filter(|t| !t.is_empty())
                                                .map(|chip| {
                                                    div()
                                                        .px(px(5.))
                                                        .py(px(1.))
                                                        .rounded(px(3.))
                                                        .bg(rgb(theme.wash))
                                                        .font_family(theme.font_mono.clone())
                                                        .text_size(px(10.))
                                                        .text_color(rgb(theme.muted))
                                                        .child(chip)
                                                }),
                                        ),
                                    )
                                })
                        }))
                    }
                }),
        );

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(toolbar)
        .child(list_body)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_core::{ProfileId, UlidGenerator};
    use omasium_store::HlcTimestamp;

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

        // Ctrl+Alt+E while closed opens maximized.
        assert!(state.toggle_maximize());
        assert!(state.open);
        assert!(state.maximized);

        // Escape Tier 7 restores to drawer width while keeping panel open!
        assert!(state.restore_from_maximize());
        assert!(state.open);
        assert!(!state.maximized);

        // Opening Agent at default width widens smoothly to 400 px when not manually resized.
        state.open_tab(PanelTab::Agent);
        assert_eq!(state.width, RIGHT_PANEL_AGENT_WIDTH);

        // Resizing clamps strictly to 280..=520 px and locks manual preference.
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

        // Closing resets maximized & presentation to Closed (0 px horizontal chrome).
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

        // Initially no note -> dot off.
        assert!(!page_has_note(&store, raw_url, None));
        let key = resolve_active_note_key(NoteScope::Page, raw_url, None, "shell").unwrap();

        // Private window WITHOUT explicit consent MUST be refused with ZERO disk writes!
        let err = save_note_with_privacy_guard(&store, &key, "secret draft", true, false)
            .expect_err("private write without consent must fail");
        assert!(matches!(err, NotesError::PrivateWriteRequiresConsent));
        assert!(!page_has_note(&store, clean_variant, None));

        // Explicit consent allows owner write -> `•` dot lights up across UTM/fragment variants!
        save_note_with_privacy_guard(&store, &key, "- check EDID serial fallback\n", true, true)
            .expect("explicit consent write succeeds");
        assert!(page_has_note(&store, raw_url, None));
        assert!(page_has_note(&store, clean_variant, None));

        // Pin-bound note stays attached even when URL drifts away from home URL!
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
}

//! Unified full-width Archive overlay (`Ctrl+H` / `Ctrl+J`, `docs/right-panel.md` §4).
//!
//! Five scopes backed live by `omasium-store` SQLite FTS5 + `omasium-notes`:
//! `Visited · Reading list · Saved · Notes · Downloads`
//!
//! - `Ctrl+H` opens at `Visited` (30-day local FTS5 browsing memory; Private visits excluded).
//! - `Ctrl+J` jumps straight to `Downloads`.
//! - Supports instant keyboard filtering, `↑`/`↓` row selection, `Enter` open, and
//!   `Shift+Delete` (or row button) forget (removing row + FTS5 index immediately).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use gpui::{
    Context, Entity, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, Role, div, prelude::*,
    px, rgb,
};
use gpui_base::input::{Input as FilterInput, InputState};
use omasium_core::Ulid;
use omasium_notes::{NoteAccessContext, NoteSummaryScope, NotesStore};
use omasium_store::{DownloadRecord, DownloadState, NoteScopeKind, Store};

use crate::{Shell, Theme};

use super::cef_engine::LiveDownloadItem;
use super::origin::tab_display_label;
use super::views::pointer_button;

/// Five unified Archive scopes (`docs/right-panel.md` §4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveScope {
    #[default]
    Visited,
    ReadingList,
    Saved,
    Notes,
    Downloads,
}

impl ArchiveScope {
    pub const ALL: [Self; 5] = [
        Self::Visited,
        Self::ReadingList,
        Self::Saved,
        Self::Notes,
        Self::Downloads,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Visited => "Visited",
            Self::ReadingList => "Reading list",
            Self::Saved => "Saved",
            Self::Notes => "Notes",
            Self::Downloads => "Downloads",
        }
    }
}

/// Action performed when opening an Archive row (`Enter` or left-click).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchiveAction {
    NavigateUrl(String),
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
    None,
}

/// Single rendered row inside the unified full-width Archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    pub id: Option<Ulid>,
    pub live_download_id: Option<u32>,
    pub download_state: Option<DownloadState>,
    pub scope: ArchiveScope,
    pub title: String,
    pub subtitle: String,
    pub meta: String,
    pub file_path: Option<String>,
    pub action: ArchiveAction,
}

/// Sanitize arbitrary user input into a safe SQLite FTS5 prefix query so punctuation
/// like `-`, `/`, `:`, or unmatched quotes never raise FTS5 syntax errors.
#[must_use]
pub fn sanitize_fts5_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"*", t.replace('"', "")))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

/// Query unified Archive entries for `scope` and optional keyboard `raw_query`.
///
/// In [`ArchiveScope::Downloads`], merges live in-progress [`LiveDownloadItem`]s from
/// `ShellController::live_downloads()` ahead of persisted SQLite [`DownloadRecord`] rows
/// (deduplicated by `store_id`).
#[must_use]
pub fn query_archive_entries(
    scope: ArchiveScope,
    raw_query: &str,
    store: Option<&Store>,
    notes_store: &NotesStore,
    fallback_visits: &[(String, String, String)],
    fallback_downloads: &[DownloadRecord],
    live_downloads: &[LiveDownloadItem],
) -> Vec<ArchiveEntry> {
    let query = raw_query.trim();
    let lower_q = query.to_ascii_lowercase();
    let fts_q = sanitize_fts5_query(query);

    match scope {
        ArchiveScope::Visited => {
            if let Some(store) = store {
                if let Some(ref fts) = fts_q
                    && let Ok(hits) = store.search_visited(fts, None, 60)
                    && !hits.is_empty()
                {
                    return hits
                        .into_iter()
                        .map(|hit| ArchiveEntry {
                            id: Some(hit.id),
                            live_download_id: None,
                            download_state: None,
                            scope,
                            title: tab_display_label(&hit.title, &hit.url_or_scope),
                            subtitle: hit.url_or_scope.clone(),
                            meta: "FTS5 match".into(),
                            file_path: None,
                            action: ArchiveAction::NavigateUrl(hit.url_or_scope),
                        })
                        .collect();
                }

                // Direct non-deleted history query with stable ULID so `Shift+Delete` forgets accurately.
                let mut out = Vec::new();
                if let Ok(mut stmt) = store.connection().prepare(
                    "SELECT id, url, title, host FROM visited_history
                     WHERE deleted_at IS NULL
                     ORDER BY visited_at_ms DESC, id DESC
                     LIMIT 80",
                ) && let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                }) {
                    for (id_str, url, title, host) in rows.flatten() {
                        let label = tab_display_label(&title, &url);
                        if !lower_q.is_empty()
                            && !label.to_ascii_lowercase().contains(&lower_q)
                            && !url.to_ascii_lowercase().contains(&lower_q)
                            && !host.to_ascii_lowercase().contains(&lower_q)
                        {
                            continue;
                        }
                        out.push(ArchiveEntry {
                            id: Ulid::from_str_checked(&id_str).ok(),
                            live_download_id: None,
                            download_state: None,
                            scope,
                            title: label,
                            subtitle: url.clone(),
                            meta: host,
                            file_path: None,
                            action: ArchiveAction::NavigateUrl(url),
                        });
                    }
                    return out;
                }
            }

            fallback_visits
                .iter()
                .filter(|(url, title, host)| {
                    lower_q.is_empty()
                        || title.to_ascii_lowercase().contains(&lower_q)
                        || url.to_ascii_lowercase().contains(&lower_q)
                        || host.to_ascii_lowercase().contains(&lower_q)
                })
                .map(|(url, title, host)| ArchiveEntry {
                    id: None,
                    live_download_id: None,
                    download_state: None,
                    scope,
                    title: tab_display_label(title, url),
                    subtitle: url.clone(),
                    meta: host.clone(),
                    file_path: None,
                    action: ArchiveAction::NavigateUrl(url.clone()),
                })
                .collect()
        }

        ArchiveScope::ReadingList => {
            let Some(store) = store else {
                return Vec::new();
            };
            let all_items = store.list_reading_items().unwrap_or_default();
            if let Some(ref fts) = fts_q
                && let Ok(hits) = store.search_reading_list(fts, 60)
                && !hits.is_empty()
            {
                let by_id: BTreeMap<Ulid, _> = all_items.into_iter().map(|r| (r.id, r)).collect();
                return hits
                    .into_iter()
                    .filter_map(|hit| {
                        let rec = by_id.get(&hit.id)?;
                        Some(ArchiveEntry {
                            id: Some(rec.id),
                            live_download_id: None,
                            download_state: None,
                            scope,
                            title: rec.title.clone(),
                            subtitle: format!("{} · {}", rec.site, rec.url),
                            meta: format!("{} · {} words", rec.status.as_str(), rec.word_count),
                            file_path: Some(rec.file_path.clone()),
                            action: ArchiveAction::OpenReadingItem {
                                id: rec.id,
                                url: rec.url.clone(),
                                title: rec.title.clone(),
                                file_path: rec.file_path.clone(),
                            },
                        })
                    })
                    .collect();
            }

            all_items
                .into_iter()
                .filter(|rec| {
                    lower_q.is_empty()
                        || rec.title.to_ascii_lowercase().contains(&lower_q)
                        || rec.url.to_ascii_lowercase().contains(&lower_q)
                        || rec.site.to_ascii_lowercase().contains(&lower_q)
                        || rec
                            .tags
                            .iter()
                            .any(|t| t.to_ascii_lowercase().contains(&lower_q))
                })
                .map(|rec| ArchiveEntry {
                    id: Some(rec.id),
                    live_download_id: None,
                    download_state: None,
                    scope,
                    title: rec.title.clone(),
                    subtitle: format!("{} · {}", rec.site, rec.url),
                    meta: format!("{} · {} words", rec.status.as_str(), rec.word_count),
                    file_path: Some(rec.file_path.clone()),
                    action: ArchiveAction::OpenReadingItem {
                        id: rec.id,
                        url: rec.url,
                        title: rec.title,
                        file_path: rec.file_path,
                    },
                })
                .collect()
        }

        ArchiveScope::Saved => {
            let Some(store) = store else {
                return Vec::new();
            };
            store
                .list_bookmarks()
                .unwrap_or_default()
                .into_iter()
                .filter(|bm| {
                    lower_q.is_empty()
                        || bm.title.to_ascii_lowercase().contains(&lower_q)
                        || bm.url.to_ascii_lowercase().contains(&lower_q)
                        || bm.canonical_url.to_ascii_lowercase().contains(&lower_q)
                        || bm.path_tags.to_ascii_lowercase().contains(&lower_q)
                })
                .map(|bm| ArchiveEntry {
                    id: Some(bm.id),
                    live_download_id: None,
                    download_state: None,
                    scope,
                    title: bm.title,
                    subtitle: bm.canonical_url,
                    meta: if bm.path_tags.is_empty() {
                        "Saved".into()
                    } else {
                        bm.path_tags
                    },
                    file_path: None,
                    action: ArchiveAction::NavigateUrl(bm.url),
                })
                .collect()
        }

        ArchiveScope::Notes => {
            let mut entries = Vec::new();
            let mut seen_paths = BTreeSet::new();

            if let Some(store) = store {
                let all_meta = store.list_notes_meta().unwrap_or_default();
                if let Some(ref fts) = fts_q
                    && let Ok(hits) = store.search_notes(fts, 60)
                    && !hits.is_empty()
                {
                    let by_id: BTreeMap<Ulid, _> =
                        all_meta.iter().map(|n| (n.id, n.clone())).collect();
                    for hit in hits {
                        if let Some(rec) = by_id.get(&hit.id)
                            && seen_paths.insert(rec.file_path.clone())
                        {
                            let is_ws = rec.scope_kind == NoteScopeKind::Workspace;
                            entries.push(ArchiveEntry {
                                id: Some(rec.id),
                                live_download_id: None,
                                download_state: None,
                                scope,
                                title: rec.title.clone(),
                                subtitle: rec
                                    .canonical_url
                                    .clone()
                                    .unwrap_or_else(|| rec.file_path.clone()),
                                meta: if is_ws {
                                    "Workspace · FTS5".into()
                                } else {
                                    "Page · FTS5".into()
                                },
                                file_path: Some(rec.file_path.clone()),
                                action: ArchiveAction::OpenNote {
                                    file_path: rec.file_path.clone(),
                                    canonical_url: rec.canonical_url.clone(),
                                    is_workspace: is_ws,
                                },
                            });
                        }
                    }
                } else {
                    for rec in all_meta {
                        let subtitle = rec
                            .canonical_url
                            .clone()
                            .unwrap_or_else(|| rec.file_path.clone());
                        if !lower_q.is_empty()
                            && !rec.title.to_ascii_lowercase().contains(&lower_q)
                            && !subtitle.to_ascii_lowercase().contains(&lower_q)
                            && !rec.file_path.to_ascii_lowercase().contains(&lower_q)
                        {
                            continue;
                        }
                        if seen_paths.insert(rec.file_path.clone()) {
                            let is_ws = rec.scope_kind == NoteScopeKind::Workspace;
                            entries.push(ArchiveEntry {
                                id: Some(rec.id),
                                live_download_id: None,
                                download_state: None,
                                scope,
                                title: rec.title,
                                subtitle,
                                meta: if is_ws { "Workspace" } else { "Page" }.into(),
                                file_path: Some(rec.file_path.clone()),
                                action: ArchiveAction::OpenNote {
                                    file_path: rec.file_path,
                                    canonical_url: rec.canonical_url,
                                    is_workspace: is_ws,
                                },
                            });
                        }
                    }
                }
            }

            // Merge owner-only plain `.md` notes directly from `notes.dir` on disk.
            if let Ok(disk_notes) = notes_store.list_notes(&NoteAccessContext::local_owner()) {
                for summary in disk_notes {
                    let path_str = summary.path.display().to_string();
                    if !seen_paths.insert(path_str.clone()) {
                        continue;
                    }
                    let title = summary
                        .title_hint
                        .clone()
                        .unwrap_or_else(|| summary.file_name.clone());
                    let is_ws = matches!(summary.scope, NoteSummaryScope::Workspace { .. });
                    if !lower_q.is_empty() {
                        let disk_body = fs::read_to_string(&summary.path).unwrap_or_default();
                        if !title.to_ascii_lowercase().contains(&lower_q)
                            && !summary.file_name.to_ascii_lowercase().contains(&lower_q)
                            && !disk_body.to_ascii_lowercase().contains(&lower_q)
                        {
                            continue;
                        }
                    }
                    entries.push(ArchiveEntry {
                        id: None,
                        live_download_id: None,
                        download_state: None,
                        scope,
                        title,
                        subtitle: path_str.clone(),
                        meta: if is_ws {
                            format!("Workspace · {} B", summary.bytes_len)
                        } else {
                            format!("Page · {} B", summary.bytes_len)
                        },
                        file_path: Some(path_str.clone()),
                        action: ArchiveAction::OpenNote {
                            file_path: path_str,
                            canonical_url: None,
                            is_workspace: is_ws,
                        },
                    });
                }
            }

            entries
        }

        ArchiveScope::Downloads => {
            let mut entries = Vec::new();
            let mut seen_store_ids = BTreeSet::new();

            // 1. Live in-progress / recent session downloads first (newest first).
            let mut sorted_live: Vec<&LiveDownloadItem> = live_downloads.iter().collect();
            sorted_live.sort_by(|a, b| {
                b.started_at_ms
                    .cmp(&a.started_at_ms)
                    .then_with(|| b.download_id.cmp(&a.download_id))
            });
            for live in sorted_live {
                if let Some(sid) = live.store_id {
                    seen_store_ids.insert(sid);
                }
                if !lower_q.is_empty()
                    && !live.filename.to_ascii_lowercase().contains(&lower_q)
                    && !live.url.to_ascii_lowercase().contains(&lower_q)
                    && !live.full_path.to_ascii_lowercase().contains(&lower_q)
                {
                    continue;
                }
                let total_opt = (live.total_bytes > 0).then_some(live.total_bytes);
                let size_label = format_download_bytes(live.received_bytes, total_opt);
                let state_label = match live.state {
                    DownloadState::Completed => "Completed".to_owned(),
                    DownloadState::InProgress => {
                        let pct = if live.total_bytes > 0 {
                            ((live.received_bytes.max(0).saturating_mul(100)) / live.total_bytes)
                                .clamp(0, 100)
                        } else {
                            i64::from(live.percent_complete.clamp(0, 100))
                        };
                        if live.current_speed > 0 {
                            format!(
                                "Downloading {pct}% · {}/s",
                                format_download_bytes(live.current_speed, None)
                            )
                        } else {
                            format!("Downloading {pct}%")
                        }
                    }
                    DownloadState::Paused => "Paused".to_owned(),
                    DownloadState::Cancelled => "Cancelled".to_owned(),
                    DownloadState::Failed => "Failed".to_owned(),
                };
                let meta = if live.is_private {
                    format!("Private · {state_label} · {size_label}")
                } else {
                    format!("{state_label} · {size_label}")
                };
                entries.push(ArchiveEntry {
                    id: live.store_id,
                    live_download_id: Some(live.download_id),
                    download_state: Some(live.state),
                    scope,
                    title: live.filename.clone(),
                    subtitle: live.full_path.clone(),
                    meta,
                    file_path: (!live.full_path.is_empty()).then_some(live.full_path.clone()),
                    action: ArchiveAction::None,
                });
            }

            // 2. Persisted SQLite download rows (deduplicated against live items).
            let downloads = store
                .and_then(|s| s.list_downloads().ok())
                .unwrap_or_else(|| fallback_downloads.to_vec());
            for dl in downloads {
                if seen_store_ids.contains(&dl.id) {
                    continue;
                }
                if !lower_q.is_empty()
                    && !dl.filename.to_ascii_lowercase().contains(&lower_q)
                    && !dl.url.to_ascii_lowercase().contains(&lower_q)
                    && !dl.target_path.to_ascii_lowercase().contains(&lower_q)
                {
                    continue;
                }
                let size_label = format_download_bytes(dl.received_bytes, dl.total_bytes);
                let state_label = match dl.state {
                    DownloadState::Completed => "Completed",
                    DownloadState::InProgress => "Downloading",
                    DownloadState::Paused => "Paused",
                    DownloadState::Cancelled => "Cancelled",
                    DownloadState::Failed => "Failed",
                };
                entries.push(ArchiveEntry {
                    id: Some(dl.id),
                    live_download_id: None,
                    download_state: Some(dl.state),
                    scope,
                    title: dl.filename,
                    subtitle: dl.target_path.clone(),
                    meta: format!("{state_label} · {size_label}"),
                    file_path: (!dl.target_path.is_empty()).then_some(dl.target_path),
                    action: ArchiveAction::None,
                });
            }
            entries
        }
    }
}

/// Forget (soft-delete + remove FTS5 index) a selected Archive entry (`Shift+Delete`).
pub fn forget_archive_entry(
    entry: &ArchiveEntry,
    store: Option<&mut Store>,
    notes_store: &NotesStore,
    now_wall_ms: u64,
) -> bool {
    let mut removed = false;
    match entry.scope {
        ArchiveScope::Visited => {
            if let (Some(store), Some(id)) = (store, entry.id) {
                removed = store.soft_delete_visited(id, now_wall_ms).unwrap_or(false);
            }
        }
        ArchiveScope::ReadingList => {
            if let (Some(store), Some(id)) = (store, entry.id) {
                removed = store
                    .soft_delete_reading_item(id, now_wall_ms)
                    .unwrap_or(false);
            }
        }
        ArchiveScope::Saved => {
            if let (Some(store), Some(id)) = (store, entry.id) {
                removed = store.soft_delete_bookmark(id, now_wall_ms).unwrap_or(false);
            }
        }
        ArchiveScope::Notes => {
            if let (Some(store), Some(id)) = (store, entry.id) {
                removed |= store
                    .soft_delete_note_meta(id, now_wall_ms)
                    .unwrap_or(false);
            }
            if let Some(ref path_str) = entry.file_path {
                let path = Path::new(path_str);
                // Only remove files strictly inside `notes_store.dir()` to prevent path escape.
                if path.parent() == Some(notes_store.dir()) && path.exists() {
                    removed |= fs::remove_file(path).is_ok();
                }
            }
        }
        ArchiveScope::Downloads => {
            if let (Some(store), Some(id)) = (store, entry.id) {
                removed = store.soft_delete_download(id, now_wall_ms).unwrap_or(false);
            }
        }
    }
    removed
}

fn format_download_bytes(received: i64, total: Option<i64>) -> String {
    let fmt_b = |b: i64| -> String {
        let b = b.max(0) as f64;
        if b >= 1024.0 * 1024.0 {
            format!("{:.1} MiB", b / (1024.0 * 1024.0))
        } else if b >= 1024.0 {
            format!("{:.1} KiB", b / 1024.0)
        } else {
            format!("{b:.0} B")
        }
    };
    match total {
        Some(t) if t > 0 && received < t => format!("{} / {}", fmt_b(received), fmt_b(t)),
        Some(t) if t > 0 => fmt_b(t),
        _ => fmt_b(received),
    }
}

/// Render the unified full-width Archive modal (`Ctrl+H` / `Ctrl+J`).
#[allow(clippy::too_many_arguments)]
pub fn render_archive_card(
    scope: ArchiveScope,
    entries: &[ArchiveEntry],
    selected_idx: usize,
    filter_entity: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let active_idx = if entries.is_empty() {
        0
    } else {
        selected_idx.min(entries.len() - 1)
    };
    let rows = entries.to_vec();

    div()
        .id("browser-archive-card")
        .role(Role::Dialog)
        .aria_label("Archive")
        .a11y_synthetic_children(|builder| {
            builder.parent_node().set_modal();
        })
        .w(px(860.))
        .max_w(px(940.))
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
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            let ks = &event.keystroke;
            if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
                return;
            }
            match ks.key.as_str() {
                "up" => {
                    this.step_archive_selection(true, cx);
                    cx.stop_propagation();
                }
                "down" => {
                    this.step_archive_selection(false, cx);
                    cx.stop_propagation();
                }
                "delete" if ks.modifiers.shift => {
                    this.forget_selected_archive_entry(cx);
                    cx.stop_propagation();
                }
                "backspace" if ks.modifiers.shift => {
                    this.forget_selected_archive_entry(cx);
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
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(theme.size + 3.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("◷ Archive · {}", scope.label())),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .when(scope == ArchiveScope::Saved, |bar| {
                            bar.child(
                                div()
                                    .id("archive-import-html")
                                    .role(Role::Button)
                                    .aria_label("Import Bookmarks HTML")
                                    .cursor_pointer()
                                    .px(px(7.))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .bg(rgb(theme.field))
                                    .border_1()
                                    .border_color(rgb(theme.border))
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.secondary))
                                    .hover(|s| {
                                        s.border_color(rgb(theme.accent))
                                            .text_color(rgb(theme.foreground))
                                    })
                                    .on_any_mouse_down(cx.listener(|this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.import_bookmarks_html_default(window, cx);
                                    }))
                                    .child("Import HTML"),
                            )
                            .child(
                                div()
                                    .id("archive-export-html")
                                    .role(Role::Button)
                                    .aria_label("Export Bookmarks HTML")
                                    .cursor_pointer()
                                    .px(px(7.))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .bg(rgb(theme.field))
                                    .border_1()
                                    .border_color(rgb(theme.border))
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.secondary))
                                    .hover(|s| {
                                        s.border_color(rgb(theme.accent))
                                            .text_color(rgb(theme.foreground))
                                    })
                                    .on_any_mouse_down(cx.listener(|this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.export_bookmarks_html_default(window, cx);
                                    }))
                                    .child("Export HTML"),
                            )
                        })
                        .child(
                            div()
                                .id("archive-close")
                                .role(Role::Button)
                                .aria_label("Close archive")
                                .cursor_pointer()
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .text_color(rgb(theme.secondary))
                                .hover(|s| {
                                    s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground))
                                })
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
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(div().flex().flex_wrap().gap(px(4.)).children(
                    ArchiveScope::ALL.into_iter().map(|s| {
                        let active = s == scope;
                        div()
                            .id(s.label())
                            .role(Role::Button)
                            .cursor_pointer()
                            .px(px(9.))
                            .py(px(4.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(rgb(if active { theme.accent } else { theme.border }))
                            .bg(rgb(if active { theme.selection } else { theme.field }))
                            .text_color(rgb(if active {
                                theme.foreground
                            } else {
                                theme.secondary
                            }))
                            .when(active, |t| t.font_weight(FontWeight::SEMIBOLD))
                            .on_any_mouse_down(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.set_archive_scope(s, cx);
                            }))
                            .child(s.label())
                    }),
                ))
                .child(
                    div()
                        .w(px(280.))
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(4.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(div().text_color(rgb(theme.secondary)).child("⌕"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(FilterInput::new(filter_entity)),
                        ),
                ),
        )
        .child(
            div()
                .id("archive-list")
                .h(px(380.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(4.))
                .map(|list| {
                    if rows.is_empty() {
                        list.child(div().py(px(28.)).text_color(rgb(theme.secondary)).child(
                            format!("No matching {} entries.", scope.label().to_lowercase()),
                        ))
                    } else {
                        list.children(rows.into_iter().enumerate().map(|(i, entry)| {
                            let is_selected = i == active_idx;
                            let clickable = !matches!(entry.action, ArchiveAction::None);
                            let open_entry = entry.clone();
                            let forget_entry = entry.clone();
                            let live_dl_id = entry.live_download_id;
                            let dl_state = entry.download_state;
                            let copy_path = entry.file_path.clone();
                            let is_download = entry.scope == ArchiveScope::Downloads;
                            let title = entry.title;
                            let subtitle = entry.subtitle;
                            let meta = entry.meta;
                            div()
                                .id(("archive-row", i))
                                .role(Role::Button)
                                .px(px(10.))
                                .py(px(7.))
                                .rounded(px(5.))
                                .bg(rgb(if is_selected {
                                    theme.selection
                                } else {
                                    theme.field
                                }))
                                .border_1()
                                .border_color(rgb(if is_selected {
                                    theme.accent
                                } else {
                                    theme.border
                                }))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(10.))
                                .when(clickable, |row| {
                                    row.cursor_pointer()
                                        .hover(|s| s.border_color(rgb(theme.accent)))
                                        .on_any_mouse_down(cx.listener(
                                            move |this, event: &MouseDownEvent, window, cx| {
                                                cx.stop_propagation();
                                                if event.button != MouseButton::Left {
                                                    return;
                                                }
                                                this.open_archive_entry(
                                                    open_entry.clone(),
                                                    Some(pointer_button(event.button)),
                                                    window,
                                                    cx,
                                                );
                                            },
                                        ))
                                })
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
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(10.))
                                                .text_color(rgb(theme.secondary))
                                                .child(subtitle),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .text_size(px(10.))
                                                .text_color(rgb(theme.secondary))
                                                .child(meta),
                                        )
                                        .when_some(
                                            live_dl_id.filter(|_| {
                                                dl_state == Some(DownloadState::InProgress)
                                            }),
                                            |row, dl_id| {
                                                row.child(
                                                    div()
                                                        .id(("archive-dl-pause", i))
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
                                                        .hover(|s| {
                                                            s.border_color(rgb(theme.accent))
                                                        })
                                                        .on_any_mouse_down(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.pause_download_by_id(
                                                                    dl_id, cx,
                                                                );
                                                            },
                                                        ))
                                                        .child("Pause"),
                                                )
                                            },
                                        )
                                        .when_some(
                                            live_dl_id.filter(|_| {
                                                dl_state == Some(DownloadState::Paused)
                                            }),
                                            |row, dl_id| {
                                                row.child(
                                                    div()
                                                        .id(("archive-dl-resume", i))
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
                                                                this.resume_download_by_id(
                                                                    dl_id, cx,
                                                                );
                                                            },
                                                        ))
                                                        .child("Resume"),
                                                )
                                            },
                                        )
                                        .when_some(
                                            live_dl_id.filter(|_| {
                                                matches!(
                                                    dl_state,
                                                    Some(
                                                        DownloadState::InProgress
                                                            | DownloadState::Paused
                                                    )
                                                )
                                            }),
                                            |row, dl_id| {
                                                row.child(
                                                    div()
                                                        .id(("archive-dl-cancel", i))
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
                                        .when_some(
                                            copy_path.filter(|p| is_download && !p.is_empty()),
                                            |row, path| {
                                                row.child(
                                                    div()
                                                        .id(("archive-dl-copy", i))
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
                                                                    path.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child("Copy path"),
                                                )
                                            },
                                        )
                                        .child(
                                            div()
                                                .id(("archive-forget", i))
                                                .role(Role::Button)
                                                .aria_label(if is_download {
                                                    "Remove download"
                                                } else {
                                                    "Forget item"
                                                })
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
                                                        this.forget_archive_item(
                                                            forget_entry.clone(),
                                                            cx,
                                                        );
                                                    },
                                                ))
                                                .child(if is_download {
                                                    "Remove"
                                                } else {
                                                    "Forget"
                                                }),
                                        ),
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
                .text_size(px(10.))
                .text_color(rgb(theme.secondary))
                .child("30-day local FTS5 archive · Private visits & downloads excluded")
                .child("↑ ↓ select · Enter open · Shift+Delete forget · Esc close"),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_core::{ProfileId, UlidGenerator};
    use omasium_notes::NoteKey;
    use omasium_store::{
        BookmarkRecord, DownloadRecord, HlcTimestamp, ReadingItemRecord, ReadingStatus,
        VisitedHistoryRecord,
    };

    #[test]
    fn archive_searches_all_five_scopes_via_fts5_and_forgets_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let notes = NotesStore::new(dir.path().join("notes"));
        let mut store = Store::open_in_memory("test-archive").unwrap();
        let mut ulids = UlidGenerator::default();
        let now = 1_700_000_000_000u64;
        let pid = ProfileId::from_ulid(ulids.generate(now));
        let hlc = HlcTimestamp::new(now, 0, "test-archive").unwrap();

        // Seed profile FK row.
        store
            .connection()
            .execute(
                "INSERT INTO profiles (id, name, kind, storage_key, is_default, sort_key, hlc_ts, deleted_at)
                 VALUES (?1, 'Main', 'human', 'main', 1, '0000', ?2, NULL)",
                (pid.as_ulid().to_string(), hlc.to_canonical_string()),
            )
            .unwrap();

        // 1. Visited history
        let visit_id = ulids.generate(now + 1);
        let hlc_visit = store.next_hlc(now + 1);
        store
            .upsert_visited_history(&VisitedHistoryRecord {
                id: visit_id,
                profile_id: pid,
                workspace_id: None,
                url: "https://doc.qt.io/qt-6/qguiapplication.html".into(),
                host: "doc.qt.io".into(),
                title: "QGuiApplication Hotplug Events".into(),
                excerpt: "Screen hotplug signal docs".into(),
                visited_at_ms: (now + 1) as i64,
                hlc_ts: hlc_visit,
                deleted_at: None,
            })
            .unwrap();

        // 2. Reading list
        let rl_id = ulids.generate(now + 2);
        let hlc_rl = store.next_hlc(now + 2);
        store
            .upsert_reading_item(
                &ReadingItemRecord {
                    id: rl_id,
                    url: "https://lwn.net/Articles/dmabuf".into(),
                    canonical_url: "https://lwn.net/Articles/dmabuf".into(),
                    title: "Zero-Copy DMA-BUF".into(),
                    site: "lwn.net".into(),
                    author: None,
                    file_path: "/tmp/dmabuf.md".into(),
                    content_sha256: "deadbeef".into(),
                    status: ReadingStatus::Unread,
                    scroll_pct: 0.0,
                    word_count: 800,
                    tags: vec!["wayland".into()],
                    saved_at_ms: (now + 2) as i64,
                    hlc_ts: hlc_rl,
                    deleted_at: None,
                },
                "Zero-copy Vulkan DMA-BUF import on Wayland",
            )
            .unwrap();

        // 3. Saved bookmark
        let bm_id = ulids.generate(now + 3);
        let hlc_bm = store.next_hlc(now + 3);
        store
            .upsert_bookmark(&BookmarkRecord {
                id: bm_id,
                profile_id: pid,
                url: "https://hyprland.org/".into(),
                canonical_url: "https://hyprland.org/".into(),
                title: "Hyprland Wiki".into(),
                path_tags: "dev/wayland".into(),
                sort_key: "0001".into(),
                created_at_ms: (now + 3) as i64,
                hlc_ts: hlc_bm,
                deleted_at: None,
            })
            .unwrap();

        // 4. Owner-only Note on disk
        let note_key = NoteKey::for_workspace("shell").unwrap();
        notes
            .write_note(
                &NoteAccessContext::local_owner(),
                &note_key,
                "# Shell scratchpad\nCheck EDID serial fallback.\n",
            )
            .unwrap();

        // 5. Download
        let dl_id = ulids.generate(now + 4);
        let hlc_dl = store.next_hlc(now + 4);
        store
            .upsert_download(&DownloadRecord {
                id: dl_id,
                profile_id: pid,
                url: "https://example.com/release.tar.zst".into(),
                target_path: "/tmp/release.tar.zst".into(),
                filename: "release.tar.zst".into(),
                mime_type: Some("application/zstd".into()),
                total_bytes: Some(2 * 1024 * 1024),
                received_bytes: 2 * 1024 * 1024,
                state: DownloadState::Completed,
                started_at_ms: (now + 4) as i64,
                completed_at_ms: Some((now + 5) as i64),
                hlc_ts: hlc_dl,
                deleted_at: None,
            })
            .unwrap();

        // Query every scope!
        let visited = query_archive_entries(
            ArchiveScope::Visited,
            "Hotplug",
            Some(&store),
            &notes,
            &[],
            &[],
            &[],
        );
        assert_eq!(visited.len(), 1);
        assert_eq!(visited[0].id, Some(visit_id));

        let reading = query_archive_entries(
            ArchiveScope::ReadingList,
            "Vulkan",
            Some(&store),
            &notes,
            &[],
            &[],
            &[],
        );
        assert_eq!(reading.len(), 1);
        assert_eq!(reading[0].id, Some(rl_id));

        let saved = query_archive_entries(
            ArchiveScope::Saved,
            "wayland",
            Some(&store),
            &notes,
            &[],
            &[],
            &[],
        );
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, Some(bm_id));

        let note_rows = query_archive_entries(
            ArchiveScope::Notes,
            "EDID",
            Some(&store),
            &notes,
            &[],
            &[],
            &[],
        );
        assert_eq!(note_rows.len(), 1);

        let dls = query_archive_entries(
            ArchiveScope::Downloads,
            "tar.zst",
            Some(&store),
            &notes,
            &[],
            &[],
            &[],
        );
        assert_eq!(dls.len(), 1);
        assert_eq!(dls[0].id, Some(dl_id));

        // Shift+Delete forget removes the visit permanently (clearing query never resurrects it!).
        assert!(forget_archive_entry(
            &visited[0],
            Some(&mut store),
            &notes,
            now + 10
        ));
        assert!(
            query_archive_entries(
                ArchiveScope::Visited,
                "",
                Some(&store),
                &notes,
                &[],
                &[],
                &[],
            )
            .is_empty()
        );
        assert!(
            query_archive_entries(
                ArchiveScope::Visited,
                "Hotplug",
                Some(&store),
                &notes,
                &[],
                &[],
                &[],
            )
            .is_empty()
        );

        // Forget Note removes the disk file too!
        assert!(forget_archive_entry(
            &note_rows[0],
            Some(&mut store),
            &notes,
            now + 11
        ));
        assert!(!notes.has_note(&note_key));
    }
}

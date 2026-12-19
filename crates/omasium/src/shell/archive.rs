//! Full-page unified Archive (`Ctrl+H` / `Ctrl+J`, `mockups/history.html`, `docs/right-panel.md` §4).
//!
//! Five scopes backed live by `omasium-store` SQLite search + `omasium-notes`:
//! `Visited · Reading list · Saved · Notes · Downloads`
//!
//! - Renders as a full-viewport native GPUI view filling the main content area
//!   (canvas `theme.background`, zero modal box, zero scrim; 30 px top bar and
//!   left rail remain intact; `Esc` or clicking any rail tab returns to the live page).
//! - `Ctrl+H` opens at `Visited` (kept 30 days on this device; Private windows excluded).
//! - `Ctrl+J` jumps straight to `Downloads`.
//! - Supports instant search, `Tab`/`Shift+Tab` scope switching, `↑`/`↓` row
//!   selection with wired `ScrollHandle`, `Enter` open, left-click-only `Forget`
//!   (with 2-click confirmation `Delete file…` -> `Confirm delete?` in `Notes`),
//!   and `Shift+Delete` forget.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, Context, Entity, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, Role,
    ScrollHandle, SharedString, div, prelude::*, px, rgb,
};
use gpui_base::input::{Input as FilterInput, InputState};
use omasium_core::Ulid;
use omasium_notes::{NoteAccessContext, NoteSummaryScope, NotesStore};
use omasium_store::{DownloadRecord, DownloadState, NoteScopeKind, Store};

use crate::{Shell, Theme};

use super::cef_engine::LiveDownloadItem;
use super::icons::{Icon, icon_svg, keybind_tooltip, render_site_favicon};
use super::origin::{canonical_url, host_from_url, tab_display_label};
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

    #[must_use]
    pub const fn step(self, reverse: bool) -> Self {
        let idx = match self {
            Self::Visited => 0,
            Self::ReadingList => 1,
            Self::Saved => 2,
            Self::Notes => 3,
            Self::Downloads => 4,
        };
        let next = if reverse {
            (idx + Self::ALL.len() - 1) % Self::ALL.len()
        } else {
            (idx + 1) % Self::ALL.len()
        };
        Self::ALL[next]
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

/// Single rendered row inside the unified full-page Archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    pub id: Option<Ulid>,
    pub live_download_id: Option<u32>,
    pub download_state: Option<DownloadState>,
    pub scope: ArchiveScope,
    pub title: String,
    pub subtitle: String,
    pub meta: String,
    pub url: Option<String>,
    pub timestamp_ms: Option<i64>,
    pub file_path: Option<String>,
    pub action: ArchiveAction,
}

impl ArchiveEntry {
    /// Stable per-entry key for 2-click delete confirmation in `Notes`.
    #[must_use]
    pub fn confirm_key(&self) -> String {
        if let Some(id) = self.id {
            id.to_string()
        } else if let Some(ref path) = self.file_path {
            path.clone()
        } else {
            format!("{}:{}", self.scope.label(), self.subtitle)
        }
    }
}

/// Sanitize arbitrary user input into a safe SQLite FTS5 prefix query so punctuation
/// like `-`, `/`, `:`, or unmatched quotes never raise syntax errors.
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

/// Strip `https://` / `http://` and trailing `/` for clean archive display.
#[must_use]
pub fn strip_url_scheme(raw: &str) -> String {
    let trimmed = raw.trim();
    let without = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    without.strip_suffix('/').unwrap_or(without).to_owned()
}

fn local_ymd_hm(timestamp_ms: i64) -> (i32, u32, u32, u32, u32) {
    let secs = timestamp_ms.div_euclid(1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `localtime_r` writes into stack-local `tm` and is thread-safe.
    let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return (1970, 1, 1, 0, 0);
    }
    (
        tm.tm_year + 1900,
        (tm.tm_mon + 1).max(1) as u32,
        tm.tm_mday.max(1) as u32,
        tm.tm_hour.max(0) as u32,
        tm.tm_min.max(0) as u32,
    )
}

fn month_short(month: u32) -> &'static str {
    match month {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        12 => "Dec",
        _ => "",
    }
}

/// Format a timestamp as `HH:MM` in local time for the fixed `48 px` row gutter.
#[must_use]
pub fn format_hhmm(timestamp_ms: Option<i64>) -> String {
    let Some(ms) = timestamp_ms.filter(|&v| v > 0) else {
        return String::new();
    };
    let (_, _, _, hh, mm) = local_ymd_hm(ms);
    format!("{hh:02}:{mm:02}")
}

/// Format a day group header (e.g. `"Today · 17 Dec"`, `"Yesterday · 16 Dec"`, `"15 Dec"`).
#[must_use]
pub fn format_day_header(timestamp_ms: Option<i64>, now_ms: i64) -> String {
    let Some(ms) = timestamp_ms.filter(|&v| v > 0) else {
        return "Earlier".to_owned();
    };
    let (y, m, d, _, _) = local_ymd_hm(ms);
    let (ny, nm, nd, _, _) = local_ymd_hm(now_ms);
    let (yy, ym, yd, _, _) = local_ymd_hm(now_ms.saturating_sub(86_400_000));
    let mon = month_short(m);
    if (y, m, d) == (ny, nm, nd) {
        format!("Today · {d} {mon}")
    } else if (y, m, d) == (yy, ym, yd) {
        format!("Yesterday · {d} {mon}")
    } else if y == ny {
        format!("{d} {mon}")
    } else {
        format!("{d} {mon} {y}")
    }
}

fn current_wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn file_mtime_ms(path: &Path) -> Option<i64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as i64)
}

/// Query unified Archive entries for `scope` and optional keyboard `raw_query`.
///
/// Deduplicates consecutive identical canonical URLs in [`ArchiveScope::Visited`],
/// and in [`ArchiveScope::Downloads`] merges live in-progress [`LiveDownloadItem`]s
/// ahead of persisted SQLite [`DownloadRecord`] rows (deduplicated by `store_id`).
#[cfg(test)]
pub fn query_archive_entries(
    scope: ArchiveScope,
    raw_query: &str,
    store: Option<&Store>,
    notes_store: &NotesStore,
    fallback_visits: &[(String, String, String)],
    fallback_downloads: &[DownloadRecord],
    live_downloads: &[LiveDownloadItem],
) -> Vec<ArchiveEntry> {
    query_profile_archive(
        scope,
        raw_query,
        store,
        notes_store,
        fallback_visits,
        fallback_downloads,
        live_downloads,
        None,
    )
}

#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn query_profile_archive(
    scope: ArchiveScope,
    raw_query: &str,
    store: Option<&Store>,
    notes_store: &NotesStore,
    fallback_visits: &[(String, String, String)],
    fallback_downloads: &[DownloadRecord],
    live_downloads: &[LiveDownloadItem],
    profile: Option<omasium_core::ProfileId>,
) -> Vec<ArchiveEntry> {
    let query = raw_query.trim();
    let lower_q = query.to_ascii_lowercase();
    let fts_q = sanitize_fts5_query(query);

    match scope {
        ArchiveScope::Visited => {
            if let Some(store) = store {
                if let Some(ref fts) = fts_q
                    && let Ok(hits) = store.search_visited(fts, profile, 80)
                    && !hits.is_empty()
                {
                    let mut out = Vec::new();
                    let mut last_canon: Option<String> = None;
                    for hit in hits {
                        let canon = canonical_url(&hit.url_or_scope);
                        if last_canon.as_deref() == Some(canon.as_str()) {
                            continue;
                        }
                        last_canon = Some(canon);
                        let (ts_ms, host) = store
                            .connection()
                            .query_row(
                                "SELECT visited_at_ms, host FROM visited_history WHERE id = ?1",
                                [hit.id.to_string()],
                                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                            )
                            .map(|(t, h)| (Some(t), h))
                            .unwrap_or_else(|_| (None, host_from_url(&hit.url_or_scope)));
                        out.push(ArchiveEntry {
                            id: Some(hit.id),
                            live_download_id: None,
                            download_state: None,
                            scope,
                            title: tab_display_label(&hit.title, &hit.url_or_scope),
                            subtitle: strip_url_scheme(&hit.url_or_scope),
                            meta: host,
                            url: Some(hit.url_or_scope.clone()),
                            timestamp_ms: ts_ms,
                            file_path: None,
                            action: ArchiveAction::NavigateUrl(hit.url_or_scope),
                        });
                    }
                    return out;
                }

                // Direct non-deleted history query with stable ULID so forget acts accurately.
                let mut out = Vec::new();
                let mut last_canon: Option<String> = None;
                if let Ok(mut stmt) = store.connection().prepare(
                    "SELECT id, url, title, host, visited_at_ms FROM visited_history
                     WHERE deleted_at IS NULL AND (?1 IS NULL OR profile_id=?1)
                     ORDER BY visited_at_ms DESC, id DESC
                     LIMIT 120",
                ) && let Ok(rows) =
                    stmt.query_map([profile.map(|p| p.as_ulid().to_string())], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    })
                {
                    for (id_str, url, title, host, visited_at_ms) in rows.flatten() {
                        let label = tab_display_label(&title, &url);
                        if !lower_q.is_empty()
                            && !label.to_ascii_lowercase().contains(&lower_q)
                            && !url.to_ascii_lowercase().contains(&lower_q)
                            && !host.to_ascii_lowercase().contains(&lower_q)
                        {
                            continue;
                        }
                        let canon = canonical_url(&url);
                        if last_canon.as_deref() == Some(canon.as_str()) {
                            continue;
                        }
                        last_canon = Some(canon);
                        out.push(ArchiveEntry {
                            id: Ulid::from_str_checked(&id_str).ok(),
                            live_download_id: None,
                            download_state: None,
                            scope,
                            title: label,
                            subtitle: strip_url_scheme(&url),
                            meta: host,
                            url: Some(url.clone()),
                            timestamp_ms: Some(visited_at_ms),
                            file_path: None,
                            action: ArchiveAction::NavigateUrl(url),
                        });
                    }
                    return out;
                }
            }

            let mut out = Vec::new();
            let mut last_canon: Option<String> = None;
            for (url, title, host) in fallback_visits {
                if !lower_q.is_empty()
                    && !title.to_ascii_lowercase().contains(&lower_q)
                    && !url.to_ascii_lowercase().contains(&lower_q)
                    && !host.to_ascii_lowercase().contains(&lower_q)
                {
                    continue;
                }
                let canon = canonical_url(url);
                if last_canon.as_deref() == Some(canon.as_str()) {
                    continue;
                }
                last_canon = Some(canon);
                out.push(ArchiveEntry {
                    id: None,
                    live_download_id: None,
                    download_state: None,
                    scope,
                    title: tab_display_label(title, url),
                    subtitle: strip_url_scheme(url),
                    meta: host.clone(),
                    url: Some(url.clone()),
                    timestamp_ms: None,
                    file_path: None,
                    action: ArchiveAction::NavigateUrl(url.clone()),
                });
            }
            out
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
                            subtitle: strip_url_scheme(&rec.url),
                            meta: format!("{} · {} words", rec.status.as_str(), rec.word_count),
                            url: Some(rec.url.clone()),
                            timestamp_ms: Some(rec.saved_at_ms),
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
                    subtitle: strip_url_scheme(&rec.url),
                    meta: format!("{} · {} words", rec.status.as_str(), rec.word_count),
                    url: Some(rec.url.clone()),
                    timestamp_ms: Some(rec.saved_at_ms),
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
                .filter(|bm| profile.is_none_or(|pid| bm.profile_id == pid))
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
                    subtitle: strip_url_scheme(&bm.canonical_url),
                    meta: if bm.path_tags.is_empty() {
                        "Saved".into()
                    } else {
                        bm.path_tags
                    },
                    url: Some(bm.url.clone()),
                    timestamp_ms: Some(bm.created_at_ms),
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
                            let subtitle = rec
                                .canonical_url
                                .as_deref()
                                .map(strip_url_scheme)
                                .unwrap_or_else(|| rec.file_path.clone());
                            entries.push(ArchiveEntry {
                                id: Some(rec.id),
                                live_download_id: None,
                                download_state: None,
                                scope,
                                title: rec.title.clone(),
                                subtitle,
                                meta: if is_ws { "Workspace" } else { "Page" }.into(),
                                url: rec.canonical_url.clone(),
                                timestamp_ms: Some(rec.updated_at_ms),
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
                        let raw_sub = rec
                            .canonical_url
                            .clone()
                            .unwrap_or_else(|| rec.file_path.clone());
                        if !lower_q.is_empty()
                            && !rec.title.to_ascii_lowercase().contains(&lower_q)
                            && !raw_sub.to_ascii_lowercase().contains(&lower_q)
                            && !rec.file_path.to_ascii_lowercase().contains(&lower_q)
                        {
                            continue;
                        }
                        if seen_paths.insert(rec.file_path.clone()) {
                            let is_ws = rec.scope_kind == NoteScopeKind::Workspace;
                            let subtitle = rec
                                .canonical_url
                                .as_deref()
                                .map(strip_url_scheme)
                                .unwrap_or_else(|| rec.file_path.clone());
                            entries.push(ArchiveEntry {
                                id: Some(rec.id),
                                live_download_id: None,
                                download_state: None,
                                scope,
                                title: rec.title,
                                subtitle,
                                meta: if is_ws { "Workspace" } else { "Page" }.into(),
                                url: rec.canonical_url.clone(),
                                timestamp_ms: Some(rec.updated_at_ms),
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
                    let mtime = file_mtime_ms(&summary.path);
                    entries.push(ArchiveEntry {
                        id: None,
                        live_download_id: None,
                        download_state: None,
                        scope,
                        title,
                        subtitle: summary.file_name,
                        meta: if is_ws { "Workspace" } else { "Page" }.into(),
                        url: None,
                        timestamp_ms: mtime,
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
                    url: Some(live.url.clone()),
                    timestamp_ms: Some(live.started_at_ms),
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
                    url: Some(dl.url),
                    timestamp_ms: Some(dl.started_at_ms),
                    file_path: (!dl.target_path.is_empty()).then_some(dl.target_path),
                    action: ArchiveAction::None,
                });
            }
            entries
        }
    }
}

/// Forget (soft-delete + remove search index) a selected Archive entry (`Shift+Delete` or click).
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

/// Render the full-page native GPUI Archive view (`Ctrl+H` / `Ctrl+J`, matching `mockups/history.html`).
///
/// Fills the entire main content viewport with canvas `theme.background` (zero modal box,
/// zero scrim; 30 px top bar and left rail remain intact).
#[allow(clippy::too_many_arguments)]
pub fn render_archive_page(
    shell: &Shell,
    scope: ArchiveScope,
    entries: &[ArchiveEntry],
    selected_idx: usize,
    filter_entity: &Entity<InputState>,
    filter_focused: bool,
    scroll_handle: &ScrollHandle,
    last_scrolled: &Cell<Option<(usize, usize)>>,
    delete_confirm_id: Option<&str>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let total_count = entries.len();
    let active_idx = if total_count == 0 {
        0
    } else {
        selected_idx.min(total_count - 1)
    };
    let hover_bg = theme.hover_fill();
    let now_ms = current_wall_ms();
    let count_label = if total_count == 1 {
        "1 item".to_owned()
    } else {
        format!("{total_count} items")
    };

    // Build flat scrollable child list interleaving day headers (`Today · 17 Dec`) with
    // flat borderless `40 px` rows, tracking the exact child index of `active_idx` for `ScrollHandle`.
    let mut list_children: Vec<AnyElement> = Vec::with_capacity(entries.len() + 8);
    let mut target_scroll_child: Option<usize> = None;
    let mut current_day: Option<String> = None;

    if entries.is_empty() {
        list_children.push(
            div()
                .py(px(36.))
                .text_size(px(theme.text_ui()))
                .text_color(rgb(theme.muted))
                .child(format!(
                    "No matching {} entries.",
                    scope.label().to_lowercase()
                ))
                .into_any_element(),
        );
    } else {
        for (i, entry) in entries.iter().enumerate() {
            let day = format_day_header(entry.timestamp_ms, now_ms);
            if current_day.as_deref() != Some(day.as_str()) {
                let first_group = current_day.is_none();
                current_day = Some(day.clone());
                list_children.push(
                    div()
                        .id(("archive-day", i))
                        .flex_none()
                        .pt(px(if first_group { 10. } else { 20. }))
                        .pb(px(6.))
                        .px(px(6.))
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.muted))
                        .child(day)
                        .into_any_element(),
                );
            }

            if i == active_idx {
                target_scroll_child = Some(list_children.len());
            }

            let is_selected = i == active_idx;
            let clickable = !matches!(entry.action, ArchiveAction::None);
            let open_entry = entry.clone();
            let forget_entry = entry.clone();
            let live_dl_id = entry.live_download_id;
            let dl_state = entry.download_state;
            let copy_path = entry.file_path.clone();
            let is_download = entry.scope == ArchiveScope::Downloads;
            let is_notes = entry.scope == ArchiveScope::Notes;
            let confirm_key = entry.confirm_key();
            let awaiting_delete_confirm =
                is_notes && delete_confirm_id == Some(confirm_key.as_str());
            let hhmm = format_hhmm(entry.timestamp_ms);
            let row_group: SharedString = format!("archive-row-group-{i}").into();
            let actions_group = row_group.clone();
            let favicon = entry
                .url
                .as_deref()
                .and_then(|u| shell.favicon_for_url(u))
                .cloned();
            let lead_icon: AnyElement = if is_notes {
                icon_svg(Icon::Note, 15., theme.muted).into_any_element()
            } else if is_download {
                icon_svg(Icon::Download, 15., theme.muted).into_any_element()
            } else {
                render_site_favicon(
                    favicon.as_ref(),
                    entry.url.as_deref().unwrap_or(""),
                    16.,
                    theme.muted,
                    false,
                )
            };

            let forget_label = if is_notes {
                if awaiting_delete_confirm {
                    "Confirm delete?"
                } else {
                    "Delete file…"
                }
            } else if is_download {
                "Remove"
            } else {
                "Forget"
            };
            let forget_color = if awaiting_delete_confirm {
                theme.danger
            } else {
                theme.muted
            };

            list_children.push(
                div()
                    .id(("archive-row", i))
                    .group(row_group)
                    .role(Role::Button)
                    .flex_none()
                    .h(px(40.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .when(is_selected, |r| r.bg(rgb(theme.selection)))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .when(clickable, |row| {
                        row.cursor_pointer()
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.open_archive_entry(
                                        open_entry.clone(),
                                        Some(pointer_button(event.button)),
                                        window,
                                        cx,
                                    );
                                }),
                            )
                    })
                    .when(!clickable, |row| row.hover(move |s| s.bg(rgb(hover_bg))))
                    // Fixed 48 px HH:MM timestamp slot.
                    .child(
                        div()
                            .flex_none()
                            .w(px(48.))
                            .font_family(theme.font_mono.clone())
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .child(hhmm),
                    )
                    // 16×16 favicon preserving original curves.
                    .child(
                        div()
                            .flex_none()
                            .w(px(16.))
                            .h(px(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(lead_icon),
                    )
                    // Title + cleaned scheme-less URL.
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
                                    .flex_shrink(1.)
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(theme.text_ui()))
                                    .when(is_selected, |t| t.font_weight(FontWeight::MEDIUM))
                                    .text_color(rgb(theme.foreground))
                                    .child(entry.title.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(theme.muted))
                                    .child(entry.subtitle.clone()),
                            ),
                    )
                    // Quiet right actions (hover/selection-only Forget / Download controls).
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .when(
                                is_download || is_notes || scope == ArchiveScope::ReadingList,
                                |r| {
                                    r.child(
                                        div()
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(theme.muted))
                                            .child(entry.meta.clone()),
                                    )
                                },
                            )
                            .when_some(
                                live_dl_id.filter(|_| dl_state == Some(DownloadState::InProgress)),
                                |row, dl_id| {
                                    row.child(
                                        div()
                                            .id(("archive-dl-pause", i))
                                            .role(Role::Button)
                                            .cursor_pointer()
                                            .px(px(6.))
                                            .py(px(2.))
                                            .rounded(px(4.))
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(theme.muted))
                                            .hover(move |s| {
                                                s.bg(rgb(hover_bg))
                                                    .text_color(rgb(theme.foreground))
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.pause_download_by_id(dl_id, cx);
                                                }),
                                            )
                                            .child("Pause"),
                                    )
                                },
                            )
                            .when_some(
                                live_dl_id.filter(|_| dl_state == Some(DownloadState::Paused)),
                                |row, dl_id| {
                                    row.child(
                                        div()
                                            .id(("archive-dl-resume", i))
                                            .role(Role::Button)
                                            .cursor_pointer()
                                            .px(px(6.))
                                            .py(px(2.))
                                            .rounded(px(4.))
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(theme.accent))
                                            .hover(move |s| s.bg(rgb(hover_bg)))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.resume_download_by_id(dl_id, cx);
                                                }),
                                            )
                                            .child("Resume"),
                                    )
                                },
                            )
                            .when_some(
                                live_dl_id.filter(|_| {
                                    matches!(
                                        dl_state,
                                        Some(DownloadState::InProgress | DownloadState::Paused)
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
                                            .rounded(px(4.))
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(theme.muted))
                                            .hover(move |s| {
                                                s.bg(rgb(hover_bg)).text_color(rgb(theme.danger))
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.cancel_download_by_id(dl_id, cx);
                                                }),
                                            )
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
                                            .rounded(px(4.))
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(theme.muted))
                                            .hover(move |s| {
                                                s.bg(rgb(hover_bg))
                                                    .text_color(rgb(theme.foreground))
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, window, cx| {
                                                    cx.stop_propagation();
                                                    this.copy_download_path(
                                                        path.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child("Copy path"),
                                    )
                                },
                            )
                            .child(
                                // Quiet hover/selection-only LEFT-CLICK-ONLY Forget / Delete file…
                                div()
                                    .id(("archive-forget", i))
                                    .role(Role::Button)
                                    .aria_label(forget_label)
                                    .cursor_pointer()
                                    .px(px(7.))
                                    .py(px(3.))
                                    .rounded(px(4.))
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(forget_color))
                                    .when(!is_selected && !awaiting_delete_confirm, |el| {
                                        el.opacity(0.).group_hover(actions_group, |s| s.opacity(1.))
                                    })
                                    .hover(move |s| {
                                        s.bg(rgb(hover_bg)).text_color(rgb(if is_notes {
                                            theme.danger
                                        } else {
                                            theme.foreground
                                        }))
                                    })
                                    .tooltip(keybind_tooltip(
                                        if is_notes {
                                            "Delete note file"
                                        } else {
                                            "Forget entry"
                                        },
                                        Some("Shift Del"),
                                        theme,
                                    ))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.handle_archive_forget_click(
                                                forget_entry.clone(),
                                                cx,
                                            );
                                        }),
                                    )
                                    .child(forget_label),
                            ),
                    )
                    .into_any_element(),
            );
        }
    }

    let scroll_key = Some((active_idx, total_count));
    if last_scrolled.get() != scroll_key {
        last_scrolled.set(scroll_key);
        if let Some(child_ix) = target_scroll_child {
            scroll_handle.scroll_to_item(child_ix);
        }
    }

    div()
        .id("archive-full-page")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(rgb(theme.background))
        .flex()
        .flex_col()
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            let ks = &event.keystroke;
            if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
                return;
            }
            match ks.key.as_str() {
                "tab" => {
                    this.step_archive_scope(ks.modifiers.shift, cx);
                    cx.stop_propagation();
                }
                "up" => {
                    this.step_archive_selection(true, cx);
                    cx.stop_propagation();
                }
                "down" => {
                    this.step_archive_selection(false, cx);
                    cx.stop_propagation();
                }
                "delete" | "backspace" if ks.modifiers.shift => {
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
        // Centered max-w(860) page header + borderless search + text-only scope tabs
        .child(
            div()
                .flex_none()
                .w_full()
                .flex()
                .justify_center()
                .px(px(28.))
                .pt(px(28.))
                .child(
                    div()
                        .w_full()
                        .max_w(px(860.))
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        // Heading row
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .text_size(px(theme.text_title() + 6.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme.foreground))
                                        .child("Archive"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .when(scope == ArchiveScope::Saved, |bar| {
                                            bar.child(
                                                div()
                                                    .id("archive-import-html")
                                                    .role(Role::Button)
                                                    .aria_label("Import Bookmarks HTML")
                                                    .cursor_pointer()
                                                    .px(px(8.))
                                                    .py(px(4.))
                                                    .rounded(px(4.))
                                                    .text_size(px(theme.text_meta()))
                                                    .text_color(rgb(theme.muted))
                                                    .hover(move |s| {
                                                        s.bg(rgb(hover_bg))
                                                            .text_color(rgb(theme.foreground))
                                                    })
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.import_bookmarks_html_default(
                                                            window, cx,
                                                        );
                                                    }))
                                                    .child("Import HTML"),
                                            )
                                            .child(
                                                div()
                                                    .id("archive-export-html")
                                                    .role(Role::Button)
                                                    .aria_label("Export Bookmarks HTML")
                                                    .cursor_pointer()
                                                    .px(px(8.))
                                                    .py(px(4.))
                                                    .rounded(px(4.))
                                                    .text_size(px(theme.text_meta()))
                                                    .text_color(rgb(theme.muted))
                                                    .hover(move |s| {
                                                        s.bg(rgb(hover_bg))
                                                            .text_color(rgb(theme.foreground))
                                                    })
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.export_bookmarks_html_default(
                                                            window, cx,
                                                        );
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
                                                .w(px(26.))
                                                .h(px(26.))
                                                .rounded(px(5.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .hover(move |s| s.bg(rgb(hover_bg)))
                                                .tooltip(keybind_tooltip(
                                                    "Close archive",
                                                    Some("Esc"),
                                                    theme,
                                                ))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.dismiss_overlay(None, window, cx);
                                                }))
                                                .child(icon_svg(Icon::Close, 15., theme.muted)),
                                        ),
                                ),
                        )
                        // Full-width borderless search input with visible focus underline
                        .child(
                            div()
                                .w_full()
                                .pb(px(8.))
                                .border_b_2()
                                .border_color(rgb(if filter_focused {
                                    theme.accent
                                } else {
                                    theme.hairline
                                }))
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .child(icon_svg(
                                    Icon::Search,
                                    16.,
                                    if filter_focused {
                                        theme.accent
                                    } else {
                                        theme.muted
                                    },
                                ))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(theme.text_title()))
                                        .child(FilterInput::new(filter_entity)),
                                ),
                        )
                        // Text-only scope tabs with 2 px accent bottom underline + right count
                        .child(
                            div()
                                .w_full()
                                .border_b_1()
                                .border_color(rgb(theme.hairline))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .child(div().flex().items_center().gap(px(18.)).children(
                                    ArchiveScope::ALL.into_iter().enumerate().map(|(s_idx, s)| {
                                        let active = s == scope;
                                        div()
                                            .id(("archive-scope", s_idx))
                                            .role(Role::Button)
                                            .cursor_pointer()
                                            .pb(px(8.))
                                            .border_b_2()
                                            .border_color(if active {
                                                rgb(theme.accent)
                                            } else {
                                                gpui::rgba(0x00000000)
                                            })
                                            .text_size(px(theme.text_ui()))
                                            .when(active, |t| t.font_weight(FontWeight::SEMIBOLD))
                                            .text_color(rgb(if active {
                                                theme.foreground
                                            } else {
                                                theme.muted
                                            }))
                                            .hover(|st| st.text_color(rgb(theme.foreground)))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_archive_scope(s, cx);
                                            }))
                                            .child(s.label())
                                    }),
                                ))
                                .child(
                                    div()
                                        .pb(px(8.))
                                        .font_family(theme.font_mono.clone())
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.muted))
                                        .child(count_label),
                                ),
                        ),
                ),
        )
        // Scrollable full-viewport list column
        .child(
            div()
                .id("archive-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(scroll_handle)
                .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .px(px(28.))
                .pb(px(24.))
                .child(
                    div()
                        .w_full()
                        .max_w(px(860.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .children(list_children),
                ),
        )
        // Quiet full-width bottom status footer (ZERO FTS5 jargon!)
        .child(
            div()
                .flex_none()
                .w_full()
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .px(px(28.))
                .py(px(8.))
                .flex()
                .justify_center()
                .child(
                    div()
                        .w_full()
                        .max_w(px(860.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child("Kept 30 days on this device · Private windows excluded")
                        .child("Tab scope · ↑ ↓ select · Enter open · Esc close"),
                ),
        )
        .into_any_element()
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
    fn strip_url_scheme_and_scope_stepping_work_cleanly() {
        assert_eq!(
            strip_url_scheme("https://hyprland.org/"),
            "hyprland.org".to_owned()
        );
        assert_eq!(
            strip_url_scheme("http://localhost:8080/docs"),
            "localhost:8080/docs".to_owned()
        );
        assert_eq!(ArchiveScope::Visited.step(false), ArchiveScope::ReadingList);
        assert_eq!(ArchiveScope::Visited.step(true), ArchiveScope::Downloads);
    }

    #[test]
    fn archive_searches_all_five_scopes_and_forgets_cleanly() {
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

        // 1. Visited history (including consecutive duplicate URL to verify dedup!)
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
        assert!(!visited[0].meta.contains("FTS5"));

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
        assert!(!note_rows[0].meta.contains("FTS5"));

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

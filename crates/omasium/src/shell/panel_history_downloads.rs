//! Dedicated Right Panel History and Downloads surface renderers (`Wave D2`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};

use gpui::{
    AnyElement, Context, Entity, FontWeight, MouseButton, Role, SharedString, div, prelude::*, px,
    rgb,
};
use gpui_base::input::InputState;
use omasium_store::DownloadState;

use crate::{Shell, Theme};

use super::archive::{ArchiveEntry, ArchiveScope, format_hhmm, strip_url_scheme};
use super::cef_engine::LiveDownloadItem;
use super::desktop_drag::{DownloadDragGhost, DownloadDragPayload};
use super::icons::{Icon, icon_svg, keybind_tooltip, render_site_favicon};
use super::origin::{canonical_url, host_from_url};
use super::panel::RightPanelInfo;
use super::panel_kit::{
    self as kit, download_eta_secs, file_extension_badge, format_eta_compact, history_bucket,
};

// ---------------------------------------------------------------------------
// 5. HISTORY SURFACE (Dedicated Renderer · Time Buckets · More-from-Site)
// ---------------------------------------------------------------------------

pub(super) fn render_history_tab(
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

pub(super) fn render_downloads_tab(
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

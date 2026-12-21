//! Single-column `Ctrl+Tab` recent-tab switcher (`BWB-1507`, `docs/plan.md`).
//!
//! Invariants:
//! - Starts immediately on index `1` (the previous MRU tab) on the first `Ctrl+Tab`.
//! - Freezes MRU order until `Ctrl` is released so repeated `Ctrl+Tab` / `Ctrl+Shift+Tab`
//!   presses cycle deterministically without mutating order mid-gesture.
//! - Zero search input box (search lives in `Ctrl+K`).
//! - `Esc` cancels without switching; releasing `Ctrl` commits the highlighted tab.

use std::time::Duration;

use gpui::{AnyElement, Role, ScrollHandle, div, prelude::*, px, rgb};
use omasium_core::TabId;

use crate::{Shell, Theme};

use super::cef_engine::ShellController;
use super::icons::{Icon, icon_svg, render_site_favicon};
use super::origin::{OriginSecurity, classify_origin, tab_display_label};

thread_local! {
    static SWITCHER_SCROLL: ScrollHandle = ScrollHandle::new();
}

/// Format elapsed duration since a tab was last focused for the fixed-width recency column.
#[must_use]
pub fn format_tab_recency(is_current: bool, elapsed: Duration) -> String {
    if is_current {
        return "Now".to_owned();
    }
    let secs = elapsed.as_secs();
    if secs < 60 {
        "<1 min".to_owned()
    } else if secs < 3600 {
        format!("{} min", secs / 60)
    } else if secs < 86_400 {
        format!("{} hr", secs / 3600)
    } else {
        format!("{} d", secs / 86_400)
    }
}

/// Single row inside the frozen single-column `Ctrl+Tab` switcher card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitcherRow {
    pub index: usize,
    pub tab_id: TabId,
    pub title: String,
    pub host: String,
    pub badge_glyph: &'static str,
    pub insecure: bool,
    pub is_pinned: bool,
    pub is_current: bool,
    pub is_selected: bool,
    pub recency: String,
}

/// Pure view-model snapshot of an active `Ctrl+Tab` MRU switcher gesture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitcherSnapshot {
    pub rows: Vec<SwitcherRow>,
    pub selected_index: usize,
}

impl SwitcherSnapshot {
    /// Build a snapshot from `controller`'s active frozen MRU cycle, if open with >= 2 tabs.
    #[must_use]
    pub fn from_controller(controller: &ShellController) -> Option<Self> {
        let cycle = controller.mru_cycle()?;
        if cycle.frozen_order.len() < 2 {
            return None;
        }
        let active_id = controller.active_tab_id();
        let now = controller.state().now_monotonic();
        let rows: Vec<SwitcherRow> = cycle
            .frozen_order
            .iter()
            .enumerate()
            .filter_map(|(idx, &tid)| {
                let tab = controller.tab(tid)?;
                let origin = classify_origin(&tab.current_url);
                let is_current = active_id == Some(tid);
                let elapsed = now.saturating_sub(tab.lifecycle.last_focused_at);
                Some(SwitcherRow {
                    index: idx,
                    tab_id: tid,
                    title: tab_display_label(&tab.title, &tab.current_url),
                    host: origin.host.clone(),
                    badge_glyph: match origin.security {
                        OriginSecurity::Internal => "◎",
                        OriginSecurity::Insecure => "⚠",
                        OriginSecurity::LocalHttp => "⌂",
                        OriginSecurity::Secure | OriginSecurity::Blank => "·",
                    },
                    insecure: origin.is_insecure_warning(),
                    is_pinned: tab.is_pinned(),
                    is_current,
                    is_selected: idx == cycle.cursor,
                    recency: format_tab_recency(is_current, elapsed),
                })
            })
            .collect();
        if rows.len() < 2 {
            return None;
        }
        Some(Self {
            rows,
            selected_index: cycle.cursor,
        })
    }

    #[must_use]
    pub fn selected_tab_id(&self) -> Option<TabId> {
        self.rows.get(self.selected_index).map(|r| r.tab_id)
    }
}

fn switcher_keycap(label: &'static str, theme: &Theme) -> impl IntoElement + use<> {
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

/// Render the compact single-column `Ctrl+Tab` recent-tab switcher overlay (no search box).
pub fn render_mru_switcher(
    shell: &Shell,
    controller: &ShellController,
    theme: &Theme,
) -> Option<impl IntoElement + use<>> {
    let snapshot = SwitcherSnapshot::from_controller(controller)?;
    let selected_id = snapshot.selected_tab_id();
    let selected_index = snapshot.selected_index;
    let scroll_handle = SWITCHER_SCROLL.with(|h| {
        h.scroll_to_item(selected_index);
        h.clone()
    });

    Some(
        div()
            .id("mru-switcher")
            .role(Role::Dialog)
            .aria_label("Recent tabs")
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(px(156.))
            .px(px(14.))
            .child(
                div()
                    .w(px(560.))
                    .max_w_full()
                    .rounded(px(8.))
                    .overflow_hidden()
                    .bg(rgb(theme.background))
                    .border_1()
                    .border_color(rgb(theme.hairline))
                    .shadow(theme.card_shadow())
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px(px(14.))
                            .py(px(8.))
                            .border_b_1()
                            .border_color(rgb(theme.hairline))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(theme.muted))
                                    .child("Recent tabs"),
                            ),
                    )
                    .child(
                        div()
                            .id("mru-switcher-list")
                            .p(px(6.))
                            .max_h(px(372.))
                            .overflow_y_scroll()
                            .track_scroll(&scroll_handle)
                            .flex()
                            .flex_col()
                            .gap(px(0.))
                            .children(snapshot.rows.into_iter().map(|row| {
                                let is_selected =
                                    row.is_selected || selected_id == Some(row.tab_id);
                                let has_host = !row.host.is_empty();
                                let tab = controller.tab(row.tab_id);
                                let tab_url = tab.map(|t| t.current_url.as_str()).unwrap_or("");
                                let is_private = tab.is_some_and(|t| t.is_private);
                                let view_id = tab.and_then(|t| t.view_id);
                                let favicon = tab.and_then(|t| {
                                    shell.favicon_for_tab(view_id, tab_url, t.profile_id)
                                });
                                let icon_color = if row.insecure {
                                    theme.danger
                                } else if is_selected {
                                    theme.accent
                                } else {
                                    theme.muted
                                };
                                let lead_icon: AnyElement = if row.insecure {
                                    icon_svg(Icon::Alert, 14., theme.danger).into_any_element()
                                } else if favicon.is_some() {
                                    render_site_favicon(
                                        favicon.as_ref(),
                                        tab_url,
                                        16.,
                                        icon_color,
                                        is_private,
                                    )
                                } else if row.is_pinned {
                                    icon_svg(Icon::Pin, 14., icon_color).into_any_element()
                                } else {
                                    render_site_favicon(None, tab_url, 15., icon_color, is_private)
                                };
                                div()
                                    .id(("mru-row", row.index))
                                    .flex_none()
                                    .relative()
                                    .overflow_hidden()
                                    .h(px(31.))
                                    .px(px(12.))
                                    .rounded(px(4.))
                                    .bg(rgb(if is_selected {
                                        theme.wash
                                    } else {
                                        theme.background
                                    }))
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
                                                    .child(lead_icon),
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
                                                            .when(has_host, |el| {
                                                                el.flex_none().max_w(px(280.))
                                                            })
                                                            .when(!has_host, |el| {
                                                                el.flex_1().min_w_0()
                                                            })
                                                            .truncate()
                                                            .text_size(px(theme.text_ui().max(13.)))
                                                            .text_color(rgb(theme.foreground))
                                                            .child(row.title),
                                                    )
                                                    .when(has_host, |el| {
                                                        el.child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .truncate()
                                                                .text_size(px(theme.text_meta()))
                                                                .text_color(rgb(theme.muted))
                                                                .child(row.host),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .w(px(56.))
                                            .flex()
                                            .justify_end()
                                            .font_family(theme.font_mono.clone())
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(if is_selected {
                                                theme.accent
                                            } else {
                                                theme.muted
                                            }))
                                            .child(row.recency),
                                    )
                            })),
                    )
                    .child(
                        div()
                            .px(px(14.))
                            .py(px(8.))
                            .bg(rgb(theme.field))
                            .border_t_1()
                            .border_color(rgb(theme.hairline))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(12.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(switcher_keycap("Tab", theme))
                                            .child("Next"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(switcher_keycap("Esc", theme))
                                            .child("Cancel"),
                                    ),
                            )
                            .child("Release Ctrl to switch"),
                    ),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::cef_engine::Page;
    use omasium::Route;

    #[test]
    fn ctrl_tab_switcher_freezes_mru_order_starts_on_previous_tab_and_commits_on_release() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        let t1 = ctrl.active_tab_id().unwrap();
        let (t2, _) = ctrl
            .open_new_tab(Page::Web(Route::Draft), Some(t1), true)
            .unwrap();
        let (t3, _) = ctrl
            .open_new_tab(Page::Web(Route::Geometry), Some(t2), true)
            .unwrap();

        // Active is t3; MRU order is [t3, t2, t1].
        assert_eq!(ctrl.active_tab_id(), Some(t3));
        assert!(SwitcherSnapshot::from_controller(&ctrl).is_none());

        // First Ctrl+Tab opens switcher starting at index 1 (previous tab t2) with frozen order.
        ctrl.begin_or_step_mru(true);
        let snap1 = SwitcherSnapshot::from_controller(&ctrl).expect("switcher open");
        let order1: Vec<TabId> = snap1.rows.iter().map(|r| r.tab_id).collect();
        assert_eq!(order1, vec![t3, t2, t1]);
        assert_eq!(snap1.selected_index, 1);
        assert_eq!(snap1.selected_tab_id(), Some(t2));
        assert!(snap1.rows[0].is_current);
        assert!(snap1.rows[1].is_selected);

        // Second Ctrl+Tab advances to t1 WITHOUT mutating frozen order!
        ctrl.begin_or_step_mru(true);
        let snap2 = SwitcherSnapshot::from_controller(&ctrl).expect("switcher still open");
        let order2: Vec<TabId> = snap2.rows.iter().map(|r| r.tab_id).collect();
        assert_eq!(order2, order1);
        assert_eq!(snap2.selected_index, 2);
        assert_eq!(snap2.selected_tab_id(), Some(t1));

        // Esc cancels without changing the active tab.
        ctrl.cancel_mru();
        assert!(SwitcherSnapshot::from_controller(&ctrl).is_none());
        assert_eq!(ctrl.active_tab_id(), Some(t3));

        // Re-open, step to t1, release Ctrl -> commits and activates t1!
        ctrl.begin_or_step_mru(true);
        ctrl.begin_or_step_mru(true);
        let _ = ctrl.commit_mru().unwrap();
        assert_eq!(ctrl.active_tab_id(), Some(t1));
        assert!(SwitcherSnapshot::from_controller(&ctrl).is_none());
    }

    #[test]
    fn switcher_formats_recency_and_uses_monochrome_rail_glyphs() {
        assert_eq!(format_tab_recency(true, Duration::from_secs(0)), "Now");
        assert_eq!(format_tab_recency(false, Duration::from_secs(12)), "<1 min");
        assert_eq!(format_tab_recency(false, Duration::from_secs(240)), "4 min");
        assert_eq!(format_tab_recency(false, Duration::from_secs(7200)), "2 hr");

        let (mut ctrl, _) = ShellController::new_with_initial_page(
            Page::Web(Route::Web("https://example.com".into())),
            None,
        );
        let t1 = ctrl.active_tab_id().unwrap();
        let _ = ctrl
            .open_new_tab(Page::Web(Route::Journal), Some(t1), true)
            .unwrap();
        ctrl.begin_or_step_mru(true);
        let snap = SwitcherSnapshot::from_controller(&ctrl).expect("switcher open");
        assert_eq!(snap.rows[0].recency, "Now");
        assert!(snap.rows.iter().all(|r| r.badge_glyph != "🔒"));
        assert_eq!(snap.rows[1].badge_glyph, "·");
    }
}

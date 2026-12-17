//! Single-column `Ctrl+Tab` recent-tab switcher (`BWB-1507`, `docs/plan.md`).
//!
//! Invariants:
//! - Starts immediately on index `1` (the previous MRU tab) on the first `Ctrl+Tab`.
//! - Freezes MRU order until `Ctrl` is released so repeated `Ctrl+Tab` / `Ctrl+Shift+Tab`
//!   presses cycle deterministically without mutating order mid-gesture.
//! - Zero search input box (search lives in `Ctrl+K`).
//! - `Esc` cancels without switching; releasing `Ctrl` commits the highlighted tab.

use gpui::{FontWeight, Role, div, prelude::*, px, rgb};
use omasium_core::TabId;

use crate::Theme;

use super::cef_engine::ShellController;
use super::origin::{OriginSecurity, classify_origin, tab_display_label};

const INSECURE_RED: u32 = 0xea6962;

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
        let rows: Vec<SwitcherRow> = cycle
            .frozen_order
            .iter()
            .enumerate()
            .filter_map(|(idx, &tid)| {
                let tab = controller.tab(tid)?;
                let origin = classify_origin(&tab.current_url);
                Some(SwitcherRow {
                    index: idx,
                    tab_id: tid,
                    title: tab_display_label(&tab.title, &tab.current_url),
                    host: origin.host.clone(),
                    badge_glyph: match origin.security {
                        OriginSecurity::Internal => "◎",
                        OriginSecurity::Insecure => "⚠",
                        OriginSecurity::LocalHttp => "⌂",
                        OriginSecurity::Secure => "🔒",
                        OriginSecurity::Blank => "○",
                    },
                    insecure: origin.is_insecure_warning(),
                    is_pinned: tab.is_pinned(),
                    is_current: active_id == Some(tid),
                    is_selected: idx == cycle.cursor,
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

/// Render the compact single-column `Ctrl+Tab` recent-tab switcher overlay (no search box).
pub fn render_mru_switcher(
    controller: &ShellController,
    theme: &Theme,
) -> Option<impl IntoElement + use<>> {
    let snapshot = SwitcherSnapshot::from_controller(controller)?;
    let selected_id = snapshot.selected_tab_id();
    Some(
        div()
            .id("mru-switcher")
            .role(Role::Dialog)
            .aria_label("Recent tabs")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(420.))
                    .max_w(px(460.))
                    .p(px(12.))
                    .rounded(px(8.))
                    .bg(rgb(theme.background))
                    .border_1()
                    .border_color(rgb(theme.accent))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .pb(px(4.))
                            .border_b_1()
                            .border_color(rgb(theme.border))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(theme.size))
                                    .text_color(rgb(theme.foreground))
                                    .child("Recent tabs"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(rgb(theme.secondary))
                                    .child("Release Ctrl to switch · Esc to cancel"),
                            ),
                    )
                    .children(snapshot.rows.into_iter().map(|row| {
                        let is_selected = row.is_selected || selected_id == Some(row.tab_id);
                        div()
                            .id(("mru-row", row.index))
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
                                    .gap(px(7.))
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(11.))
                                            .text_color(rgb(if row.insecure {
                                                INSECURE_RED
                                            } else if is_selected {
                                                theme.accent
                                            } else {
                                                theme.secondary
                                            }))
                                            .child(if row.is_pinned {
                                                "◈"
                                            } else {
                                                row.badge_glyph
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(rgb(if is_selected {
                                                theme.foreground
                                            } else {
                                                theme.secondary
                                            }))
                                            .when(is_selected, |t| {
                                                t.font_weight(FontWeight::SEMIBOLD)
                                            })
                                            .child(row.title),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .text_size(px(10.))
                                            .text_color(rgb(theme.secondary))
                                            .child(row.host),
                                    )
                                    .when(row.is_current && !row.is_selected, |el| {
                                        el.child(
                                            div()
                                                .px(px(4.))
                                                .py(px(1.))
                                                .rounded(px(3.))
                                                .bg(rgb(theme.field))
                                                .text_size(px(9.))
                                                .text_color(rgb(theme.secondary))
                                                .child("Current"),
                                        )
                                    })
                                    .when(row.is_selected, |el| {
                                        el.child(
                                            div()
                                                .text_size(px(10.))
                                                .text_color(rgb(theme.accent))
                                                .child("Switch ↵"),
                                        )
                                    }),
                            )
                    })),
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
}

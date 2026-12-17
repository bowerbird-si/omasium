//! Fixed 30 px zero-jump top chrome bar (`BWB-1497`, `BWB-1498`,
//! `docs/right-panel.md` §1).
//!
//! Spatial invariants:
//! - Exact 30 px height spanning the full window width.
//! - Left cluster (`◧` + quiet workspace/profile chip) stays at the exact same
//!   top-left pixel coordinates whether the left rail is open or folded (0 px travel).
//! - Center: inspectable Origin Pill (conspicuous warning styling for insecure
//!   non-localhost `http://`, quiet clean styling for HTTPS and `omasium://`),
//!   transitioning cleanly into the editable URL/search input on click or `Ctrl+L`,
//!   plus compact `⌕` search trigger.
//! - Right cluster: `◨` Right Panel toggle pinned alone on the far right with a
//!   reserved quiet `•` accent-dot slot and 0 px right chrome when closed.

use std::time::{Duration, Instant};

use gpui::accesskit::Action as A11yActionKind;
use gpui::{Context, Entity, FontWeight, MouseButton, Role, div, prelude::*, px, rgb, rgba};
use gpui_base::input::{Input as AddressInput, InputState};
use omasium_config::PanelTab;
use omasium_store::DownloadState;

use crate::{Shell, Theme};

use super::cef_engine::ShellController;
use super::layout::{
    TOP_BAR_BUTTON_HEIGHT, TOP_BAR_BUTTON_WIDTH, TOP_BAR_GAP, TOP_BAR_HEIGHT, TOP_BAR_PADDING_X,
};
use super::origin::{OriginSecurity, classify_origin};
use super::views::OverlayKind;

/// Warning accent color (Gruvbox warm red) for conspicuous insecure non-localhost HTTP.
const INSECURE_RED: u32 = 0xea6962;
const INSECURE_TINT_RGBA: u32 = 0xea696226;
/// Subtle amber tint for lowered Shield (`ShieldMode::Off`, `docs/shield.md` §3).
const LOWERED_SHIELD_TINT_RGBA: u32 = 0xd8a65726;

/// Pure testable snapshot for the transient Top Bar Download Pill (`docs/downloads-media.md` §1).
///
/// Rendered ONLY while at least one download is active (`InProgress`/`Paused`) OR within
/// `linger` (default 15 s) after completion; occupies **0 px** when idle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadPillSnapshot {
    pub active_count: usize,
    pub completed_count: usize,
    pub aggregate_percent: Option<i32>,
    pub label: String,
}

/// Pure testable snapshot for the transient Folded-Rail Audio Pill (`docs/downloads-media.md` §2).
///
/// Rendered ONLY when the left rail is folded AND at least one tab is audible;
/// occupies **0 px** when the rail is open or no tabs are audible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioPillSnapshot {
    pub audible_count: usize,
    pub any_unmuted: bool,
    pub label: String,
}

/// Compute whether the transient Top Bar Download Pill should appear at `now`.
/// Returns `None` (0 px) when idle or past the 15 s post-completion linger window.
#[must_use]
pub fn compute_download_pill(
    controller: &ShellController,
    now: Instant,
    linger: Duration,
) -> Option<DownloadPillSnapshot> {
    let live = controller.live_downloads();
    let mut active_count = 0usize;
    let mut completed_count = 0usize;
    let mut total_received: i64 = 0;
    let mut total_expected: i64 = 0;
    let mut known_total = false;
    let mut fallback_pct_sum: i64 = 0;
    let mut fallback_pct_cnt: i64 = 0;

    for item in &live {
        match item.state {
            DownloadState::InProgress | DownloadState::Paused => {
                active_count += 1;
                if item.total_bytes > 0 {
                    known_total = true;
                    total_received = total_received.saturating_add(item.received_bytes.max(0));
                    total_expected = total_expected.saturating_add(item.total_bytes);
                } else if item.percent_complete >= 0 {
                    fallback_pct_sum += i64::from(item.percent_complete.clamp(0, 100));
                    fallback_pct_cnt += 1;
                }
            }
            DownloadState::Completed => {
                completed_count += 1;
            }
            DownloadState::Cancelled | DownloadState::Failed => {}
        }
    }

    if active_count > 0 {
        let pct = if known_total && total_expected > 0 {
            Some(((total_received.saturating_mul(100)) / total_expected).clamp(0, 100) as i32)
        } else if fallback_pct_cnt > 0 {
            Some((fallback_pct_sum / fallback_pct_cnt).clamp(0, 100) as i32)
        } else {
            None
        };
        let label = match pct {
            Some(p) if active_count == 1 => format!("↓ {p}%"),
            Some(p) => format!("↓ {active_count} · {p}%"),
            None if active_count == 1 => "↓".to_owned(),
            None => format!("↓ {active_count}"),
        };
        return Some(DownloadPillSnapshot {
            active_count,
            completed_count,
            aggregate_percent: pct,
            label,
        });
    }

    if !controller.download_pill_dismissed()
        && completed_count > 0
        && let Some(completed_at) = controller.last_download_completed_at()
        && now.saturating_duration_since(completed_at) < linger
    {
        let label = if completed_count == 1 {
            "↓ ✓".to_owned()
        } else {
            format!("↓ ✓ {completed_count}")
        };
        return Some(DownloadPillSnapshot {
            active_count: 0,
            completed_count,
            aggregate_percent: Some(100),
            label,
        });
    }

    None
}

/// Compute whether the transient Folded-Rail Audio Pill should appear.
/// Returns `None` (0 px) unless the left rail is folded AND `>= 1` tab is audible.
#[must_use]
pub fn compute_folded_audio_pill(controller: &ShellController) -> Option<AudioPillSnapshot> {
    if !controller.rail_folded() {
        return None;
    }
    let audible = controller.audible_views();
    if audible.is_empty() {
        return None;
    }
    let any_unmuted = audible.iter().any(|(_, st)| !st.muted);
    let glyph = if any_unmuted { "🔊" } else { "🔇" };
    let label = if audible.len() == 1 {
        glyph.to_owned()
    } else {
        format!("{glyph} {}", audible.len())
    };
    Some(AudioPillSnapshot {
        audible_count: audible.len(),
        any_unmuted,
        label,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn render_top_bar(
    committed_url: &str,
    workspace_label: &str,
    address_entity: &Entity<InputState>,
    rail_open: bool,
    right_panel_open: bool,
    has_note: bool,
    show_lowered_shield: bool,
    download_pill: Option<DownloadPillSnapshot>,
    audio_pill: Option<AudioPillSnapshot>,
    downloads_popover_open: bool,
    media_popover_open: bool,
    reader_active: bool,
    editing: bool,
    invalid: bool,
    busy: bool,
    palette_open: bool,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let origin = classify_origin(committed_url);
    let insecure = origin.is_insecure_warning();
    let workspace_chip_text = workspace_label.to_owned();
    let dialog_entity = cx.entity().downgrade();

    let rail_toggle = div()
        .id("rail-toggle")
        .role(Role::Button)
        .aria_label("Toggle left rail")
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(13.))
        .bg(rgb(if rail_open {
            theme.selection
        } else {
            theme.field
        }))
        .text_color(rgb(if rail_open {
            theme.accent
        } else {
            theme.secondary
        }))
        .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
        .on_click(cx.listener(|this, _, window, cx| this.toggle_rail(window, cx)))
        .child("◧");

    let workspace_chip = div()
        .id("workspace-chip")
        .role(Role::Button)
        .aria_label(format!("Workspace {workspace_chip_text}"))
        .flex_none()
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .px(px(6.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .gap(px(4.))
        .cursor_pointer()
        .text_size(px((theme.size - 0.5).max(11.)))
        .text_color(rgb(theme.foreground))
        .hover(|s| s.bg(rgb(theme.selection)))
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_overlay(OverlayKind::WorkspaceDropdown, window, cx)
        }))
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .child(workspace_chip_text),
        )
        .child(
            div()
                .text_size(px(9.))
                .text_color(rgb(theme.secondary))
                .child("▾"),
        );

    let left_cluster = div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(TOP_BAR_GAP))
        .child(rail_toggle)
        .child(workspace_chip);

    // Leading identity/security badge inside the Origin Pill also serves as the
    // accessible "Page details" trigger (`scripts/a11y-smoke` + site-info UX).
    let identity_badge = div()
        .id("Page details")
        .role(Role::Button)
        .aria_label("Page details")
        .flex_none()
        .h(px(18.))
        .px(px(if insecure { 5. } else { 3. }))
        .rounded(px(3.))
        .flex()
        .items_center()
        .gap(px(4.))
        .cursor_pointer()
        .when(insecure, |b| b.bg(rgba(INSECURE_TINT_RGBA)))
        .text_color(rgb(match origin.security {
            OriginSecurity::Insecure => INSECURE_RED,
            OriginSecurity::Secure => theme.accent,
            OriginSecurity::LocalHttp | OriginSecurity::Internal | OriginSecurity::Blank => {
                theme.secondary
            }
        }))
        .hover(|s| s.bg(rgb(theme.selection)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            // Prevent the enclosing Origin Pill from entering URL edit mode.
            cx.stop_propagation();
        })
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_overlay(OverlayKind::Dialog, window, cx);
        }))
        .on_a11y_action(A11yActionKind::Click, move |_, window, cx| {
            let _ = dialog_entity.update(cx, |this, cx| {
                this.open_overlay(OverlayKind::Dialog, window, cx);
            });
        })
        .child(div().text_size(px(11.)).child(origin.badge_glyph()))
        .when(insecure, |b| {
            b.child(
                div()
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Not secure"),
            )
        });

    let pill_border = if invalid {
        rgb(theme.sun)
    } else if editing {
        rgb(theme.accent)
    } else if insecure {
        rgb(INSECURE_RED)
    } else {
        rgb(theme.border)
    };

    let origin_pill = div()
        .id("origin-pill-shell")
        .flex_1()
        .min_w_0()
        .max_w(px(580.))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .px(px(6.))
        .rounded(px(5.))
        .flex()
        .items_center()
        .gap(px(5.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(pill_border)
        .text_size(px((theme.size - 0.5).max(11.)))
        .child(identity_badge)
        .map(|pill| {
            if editing {
                pill.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(AddressInput::new(address_entity)),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(10.))
                        .text_color(rgb(if invalid { theme.sun } else { theme.secondary }))
                        .child(if invalid { "!" } else { "↵" }),
                )
            } else {
                let scheme = origin.scheme_prefix.clone();
                let host = origin.host.clone();
                let path = origin.path.clone();
                let full_label = if origin.full_url.is_empty() {
                    "Address".to_owned()
                } else {
                    format!("Address: {}", origin.full_url)
                };
                pill.child(
                    div()
                        .id("origin-pill")
                        .role(Role::Button)
                        .aria_label(full_label)
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .cursor_text()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.begin_address_edit(window, cx);
                        }))
                        .when(!scheme.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .text_color(rgb(if insecure {
                                        INSECURE_RED
                                    } else {
                                        theme.secondary
                                    }))
                                    .child(scheme),
                            )
                        })
                        .child(
                            div()
                                .flex_none()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if origin.security == OriginSecurity::Blank {
                                    theme.secondary
                                } else {
                                    theme.foreground
                                }))
                                .child(host),
                        )
                        .when(!path.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(rgb(theme.secondary))
                                    .child(path),
                            )
                        }),
                )
                .when(show_lowered_shield, |pill| {
                    // Subtle lowered-shield indicator ONLY when `ShieldMode::Off` (`docs/shield.md` §3).
                    pill.child(
                        div()
                            .id("origin-shield-lowered")
                            .role(Role::Button)
                            .aria_label("Shield lowered on this site")
                            .flex_none()
                            .h(px(18.))
                            .px(px(5.))
                            .rounded(px(3.))
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .cursor_pointer()
                            .bg(rgba(LOWERED_SHIELD_TINT_RGBA))
                            .text_size(px(10.))
                            .text_color(rgb(theme.sun))
                            .hover(|s| s.bg(rgb(theme.selection)))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_right_panel_tab(PanelTab::About, window, cx);
                            }))
                            .child(div().size(px(5.)).rounded_full().bg(rgb(theme.sun))),
                    )
                })
                .when(busy, |pill| {
                    pill.child(
                        div()
                            .flex_none()
                            .text_size(px(10.))
                            .text_color(rgb(theme.accent))
                            .child("◌"),
                    )
                })
                .child(
                    div()
                        .id("origin-reader-toggle")
                        .role(Role::Button)
                        .aria_label("Toggle Reader Mode")
                        .flex_none()
                        .h(px(18.))
                        .px(px(4.))
                        .rounded(px(3.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_size(px(10.))
                        .bg(rgb(if reader_active {
                            theme.selection
                        } else {
                            theme.background
                        }))
                        .text_color(rgb(if reader_active {
                            theme.accent
                        } else {
                            theme.secondary
                        }))
                        .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_reader_mode(window, cx);
                        }))
                        .child("Aa"),
                )
            }
        });

    let search_trigger = div()
        .id("search-trigger")
        .role(Role::Button)
        .aria_label("Search or command palette")
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(13.))
        .bg(rgb(if palette_open {
            theme.selection
        } else {
            theme.field
        }))
        .text_color(rgb(if palette_open {
            theme.accent
        } else {
            theme.secondary
        }))
        .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_overlay(OverlayKind::Palette, window, cx);
        }))
        .child("⌕");

    let center_cluster = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .child(origin_pill)
        .child(search_trigger);

    // Pinned ALONE on the far right with a reserved quiet `•` accent-dot slot.
    let right_panel_toggle = div()
        .id("right-panel-toggle")
        .role(Role::Button)
        .aria_label("Toggle right panel")
        .relative()
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(13.))
        .bg(rgb(if right_panel_open {
            theme.selection
        } else {
            theme.field
        }))
        .text_color(rgb(if right_panel_open {
            theme.accent
        } else {
            theme.secondary
        }))
        .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
        .on_click(cx.listener(|this, _, window, cx| this.toggle_right_panel(window, cx)))
        .child("◨")
        .child(
            // Reserved 5×5 dot slot: zero layout shift when a page note is present.
            div()
                .absolute()
                .top(px(3.))
                .right(px(3.))
                .size(px(5.))
                .rounded_full()
                .when(has_note, |dot| dot.bg(rgb(theme.accent))),
        );

    // Transient right-cluster pills (0 px when idle) beside far-right `◨•` toggle.
    let right_cluster = div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(TOP_BAR_GAP))
        .when_some(audio_pill, |cluster, pill| {
            cluster.child(
                div()
                    .id("top-bar-audio-pill")
                    .role(Role::Button)
                    .aria_label(format!("Audible tabs ({})", pill.audible_count))
                    .flex_none()
                    .h(px(TOP_BAR_BUTTON_HEIGHT))
                    .px(px(6.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(11.))
                    .bg(rgb(if media_popover_open {
                        theme.selection
                    } else {
                        theme.background
                    }))
                    .border_1()
                    .border_color(rgb(if media_popover_open {
                        theme.accent
                    } else {
                        theme.border
                    }))
                    .text_color(rgb(if pill.any_unmuted {
                        theme.accent
                    } else {
                        theme.secondary
                    }))
                    .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_overlay(OverlayKind::MediaPopover, window, cx);
                    }))
                    .child(pill.label),
            )
        })
        .when_some(download_pill, |cluster, pill| {
            let is_active_dl = pill.active_count > 0;
            cluster.child(
                div()
                    .id("top-bar-download-pill")
                    .role(Role::Button)
                    .aria_label("Downloads")
                    .flex_none()
                    .h(px(TOP_BAR_BUTTON_HEIGHT))
                    .px(px(7.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(rgb(if downloads_popover_open {
                        theme.selection
                    } else {
                        theme.background
                    }))
                    .border_1()
                    .border_color(rgb(if downloads_popover_open || is_active_dl {
                        theme.accent
                    } else {
                        theme.border
                    }))
                    .text_color(rgb(if is_active_dl {
                        theme.accent
                    } else {
                        theme.foreground
                    }))
                    .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_overlay(OverlayKind::DownloadPopover, window, cx);
                    }))
                    .child(pill.label),
            )
        })
        .child(right_panel_toggle);

    div()
        .id("top-chrome-bar")
        .flex_none()
        .w_full()
        .h(px(TOP_BAR_HEIGHT))
        .px(px(TOP_BAR_PADDING_X))
        .flex()
        .items_center()
        .gap(px(TOP_BAR_GAP))
        .bg(rgb(theme.field))
        .border_b_1()
        .border_color(rgb(theme.border))
        .child(left_cluster)
        .child(center_cluster)
        .child(right_cluster)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::cef_engine::{DOWNLOAD_PILL_LINGER, Page, ShellController};
    use crate::shell::host_protocol::HelperExtensionEvent;
    use omasium::Route;
    use omasium_store::Store;

    #[test]
    fn download_pill_is_zero_px_when_idle_lingers_for_15s_and_dismisses_cleanly() {
        let store = Store::open_in_memory("topbar-dl-pill").unwrap();
        let (mut ctrl, _) =
            ShellController::new_with_initial_page(Page::Web(Route::Journal), Some(store));
        let vid = ctrl.active_view_id().unwrap();
        let t0 = Instant::now();

        // 0 px when completely idle.
        assert_eq!(compute_download_pill(&ctrl, t0, DOWNLOAD_PILL_LINGER), None);

        // Active download -> visible with live progress percentage.
        ctrl.on_helper_extension_event_at(
            HelperExtensionEvent::DownloadStarted {
                download_id: 1,
                view_id: vid.raw(),
                url: "https://example.com/app.tar.zst".into(),
                original_url: "https://example.com/app.tar.zst".into(),
                suggested_name: "app.tar.zst".into(),
                full_path: "/tmp/app.tar.zst".into(),
                mime_type: "application/zstd".into(),
                total_bytes: 1000,
                is_private: false,
            },
            t0,
        );
        ctrl.on_helper_extension_event_at(
            HelperExtensionEvent::DownloadProgress {
                download_id: 1,
                view_id: vid.raw(),
                full_path: "/tmp/app.tar.zst".into(),
                received_bytes: 400,
                total_bytes: 1000,
                percent_complete: 40,
                current_speed: 500,
                is_paused: false,
                is_private: false,
            },
            t0 + Duration::from_secs(1),
        );
        let active_pill =
            compute_download_pill(&ctrl, t0 + Duration::from_secs(1), DOWNLOAD_PILL_LINGER)
                .expect("pill visible during active download");
        assert_eq!(active_pill.active_count, 1);
        assert_eq!(active_pill.aggregate_percent, Some(40));
        assert_eq!(active_pill.label, "↓ 40%");

        // Completion -> lingers for 15 s, then drops back to 0 px (`None`).
        let done_at = t0 + Duration::from_secs(2);
        ctrl.on_helper_extension_event_at(
            HelperExtensionEvent::DownloadCompleted {
                download_id: 1,
                view_id: vid.raw(),
                url: "https://example.com/app.tar.zst".into(),
                full_path: "/tmp/app.tar.zst".into(),
                mime_type: "application/zstd".into(),
                received_bytes: 1000,
                total_bytes: 1000,
                is_private: false,
                origin_xattr_written: true,
            },
            done_at,
        );
        let done_pill = compute_download_pill(
            &ctrl,
            done_at + Duration::from_secs(14),
            DOWNLOAD_PILL_LINGER,
        )
        .expect("pill lingers within 15s after completion");
        assert_eq!(done_pill.active_count, 0);
        assert_eq!(done_pill.label, "↓ ✓");

        assert_eq!(
            compute_download_pill(
                &ctrl,
                done_at + Duration::from_secs(15),
                DOWNLOAD_PILL_LINGER
            ),
            None,
            "pill MUST disappear to 0 px once 15s linger expires"
        );

        // Explicit dismiss immediately hides lingering pill while a new download re-shows it.
        ctrl.dismiss_download_pill();
        assert_eq!(
            compute_download_pill(
                &ctrl,
                done_at + Duration::from_secs(3),
                DOWNLOAD_PILL_LINGER
            ),
            None
        );
    }

    #[test]
    fn folded_rail_audio_pill_appears_only_when_rail_folded_and_audible() {
        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        let vid = ctrl.active_view_id().unwrap();

        // Silent + rail open -> 0 px.
        assert_eq!(compute_folded_audio_pill(&ctrl), None);

        // Audible + rail OPEN -> 0 px (rail itself shows per-tab speaker glyph).
        ctrl.on_helper_extension_event(HelperExtensionEvent::AudioStateChanged {
            view_id: vid.raw(),
            audible: true,
            muted: false,
            has_video_access: false,
            has_audio_access: false,
        });
        assert!(!ctrl.rail_folded());
        assert_eq!(compute_folded_audio_pill(&ctrl), None);

        // Fold rail -> Audio Pill appears!
        ctrl.set_rail_folded(true);
        let pill =
            compute_folded_audio_pill(&ctrl).expect("folded rail + audible shows Audio Pill");
        assert_eq!(pill.audible_count, 1);
        assert!(pill.any_unmuted);
        assert_eq!(pill.label, "🔊");

        // Toggle mute via `Alt+Shift+M` controller path -> switches glyph to muted.
        let _ = ctrl.toggle_active_tab_mute();
        let muted_pill = compute_folded_audio_pill(&ctrl).unwrap();
        assert!(!muted_pill.any_unmuted);
        assert_eq!(muted_pill.label, "🔇");

        // Audio stops -> back to 0 px.
        ctrl.on_helper_extension_event(HelperExtensionEvent::AudioStateChanged {
            view_id: vid.raw(),
            audible: false,
            muted: true,
            has_video_access: false,
            has_audio_access: false,
        });
        assert_eq!(compute_folded_audio_pill(&ctrl), None);
    }
}

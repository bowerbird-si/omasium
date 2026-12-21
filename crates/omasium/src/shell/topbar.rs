//! Fixed 30 px symmetric top chrome bar (`Fable 5.2`, `docs/right-panel.md` §1).
//!
//! Spatial invariants:
//! - Exact 30 px height spanning the full window width with true `1fr auto 1fr`
//!   symmetry (`flex_1().basis(px(0.))` left & right clusters) so the centered
//!   Origin Pill sits dead-center and aligns with the Command Palette axis.
//! - Left cluster: `[◧]` rail toggle alone when the rail is expanded (under the
//!   default Vivaldi-style `rail_top` workspace switcher), revealing the quiet
//!   workspace chip beside `[◧]` ONLY when folded (or when `topbar` placement
//!   is configured).
//! - Center: inspectable Origin Pill (`hairline` border at rest, `accent` only
//!   while editing, `danger` for insecure non-localhost HTTP) with crisp SVG
//!   identity badge (`Page details` a11y trigger), optional lowered-shield SVG,
//!   and Reader toggle.
//! - Right cluster: transient Download Pill & folded-rail Audio Pill (0 px when
//!   idle), quiet icon toggles (Command Palette, Archive, Tab Overview, Right
//!   Panel with reserved 5×5 note dot) — all transparent at rest, `hover_fill`
//!   on hover, `accent` when active, with Omarchy hover keybind tooltips and
//!   held-Ctrl hints (`⇧B`, `K`, `H`, `⇧A`).

use std::time::{Duration, Instant};

use gpui::accesskit::Action as A11yActionKind;
use gpui::{
    Context, Entity, FontWeight, Hsla, MouseButton, MouseDownEvent, Role, div, prelude::*, px, rgb,
};
use gpui_base::input::{Input as AddressInput, InputState};
use omasium_config::PanelTab;
use omasium_store::DownloadState;

use crate::{Shell, Theme};

use super::cef_engine::ShellController;
use super::extensions::PinnedExtensionBadge;
use super::icons::{Icon, icon_svg, keybind_tooltip, workspace_icon};
use super::layout::{
    TOP_BAR_BUTTON_HEIGHT, TOP_BAR_BUTTON_WIDTH, TOP_BAR_GAP, TOP_BAR_HEIGHT, TOP_BAR_PADDING_X,
    WorkspaceSwitcherPlacement,
};
use super::origin::{OriginSecurity, classify_origin};
use super::views::OverlayKind;

/// Pure testable snapshot of the Top Bar Back / Forward / Reload-Stop button state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TopbarNavState {
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub is_loading: bool,
}

impl TopbarNavState {
    #[must_use]
    pub fn from_controller(controller: &ShellController) -> Self {
        let nav = controller.active_nav_state();
        Self {
            can_go_back: nav.can_go_back,
            can_go_forward: nav.can_go_forward,
            is_loading: nav.is_loading,
        }
    }

    #[must_use]
    pub const fn reload_button_label(self) -> &'static str {
        if self.is_loading { "Stop" } else { "Reload" }
    }

    #[must_use]
    pub const fn reload_button_shortcut(self) -> &'static str {
        if self.is_loading { "Esc" } else { "Ctrl+R" }
    }
}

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

fn ctrl_hint_chip(text: &'static str, theme: &Theme) -> gpui::Div {
    div()
        .px(px(3.))
        .py(px(1.))
        .rounded(px(3.))
        .bg(rgb(theme.accent))
        .font_family(theme.font_mono.clone())
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(theme.background))
        .child(text)
}

#[allow(clippy::too_many_arguments)]
pub fn render_top_bar(
    committed_url: &str,
    workspace_label: &str,
    workspace_icon_key: Option<&str>,
    is_private_workspace: bool,
    workspace_placement: WorkspaceSwitcherPlacement,
    address_entity: &Entity<InputState>,
    rail_open: bool,
    right_panel_open: bool,
    has_note: bool,
    show_lowered_shield: bool,
    restart_available: bool,
    download_pill: Option<DownloadPillSnapshot>,
    audio_pill: Option<AudioPillSnapshot>,
    downloads_panel_open: bool,
    media_popover_open: bool,
    reader_active: bool,
    styler_font: Option<omasium_config::ReaderFontFamily>,
    active_zoom_percent: u32,
    pinned_extensions: Vec<PinnedExtensionBadge>,
    editing: bool,
    invalid: bool,
    nav_state: TopbarNavState,
    active_overlay: Option<OverlayKind>,
    ctrl_hints_visible: bool,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let styler_active = styler_font.is_some();
    let origin = classify_origin(committed_url);
    let insecure = origin.is_insecure_warning();
    let workspace_chip_text = workspace_label.to_owned();
    let dialog_entity = cx.entity().downgrade();
    let hover_bg = theme.hover_fill();
    let palette_open = active_overlay == Some(OverlayKind::Palette);
    let archive_open = active_overlay == Some(OverlayKind::Archive);
    let overview_open = active_overlay == Some(OverlayKind::TabOverview);
    let workspace_open = active_overlay == Some(OverlayKind::WorkspaceDropdown);

    let show_topbar_workspace_chip = match workspace_placement {
        WorkspaceSwitcherPlacement::Topbar => true,
        WorkspaceSwitcherPlacement::RailTop | WorkspaceSwitcherPlacement::RailBottom => !rail_open,
    };

    let rail_icon_color = if rail_open { theme.accent } else { theme.muted };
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
        .hover(move |s| s.bg(rgb(hover_bg)))
        .tooltip(keybind_tooltip("Toggle rail", Some("Ctrl ⇧ B"), theme))
        .on_click(cx.listener(|this, _, window, cx| this.toggle_rail(window, cx)))
        .child(if ctrl_hints_visible {
            ctrl_hint_chip("⇧B", theme).into_any_element()
        } else {
            icon_svg(Icon::RailLeft, 15., rail_icon_color).into_any_element()
        });

    let back_button = div()
        .id("topbar-nav-back")
        .role(Role::Button)
        .aria_label("Back")
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .tooltip(keybind_tooltip("Back", Some("Alt+Left"), theme))
        .when(nav_state.can_go_back, |btn| {
            btn.cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .on_click(cx.listener(|this, _, window, cx| this.navigate_back(window, cx)))
        })
        .when(!nav_state.can_go_back, |btn| btn.opacity(0.42))
        .child(icon_svg(
            Icon::ArrowLeft,
            14.,
            if nav_state.can_go_back {
                theme.foreground
            } else {
                theme.muted
            },
        ));

    let forward_button = div()
        .id("topbar-nav-forward")
        .role(Role::Button)
        .aria_label("Forward")
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .tooltip(keybind_tooltip("Forward", Some("Alt+Right"), theme))
        .when(nav_state.can_go_forward, |btn| {
            btn.cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .on_click(cx.listener(|this, _, window, cx| this.navigate_forward(window, cx)))
        })
        .when(!nav_state.can_go_forward, |btn| btn.opacity(0.42))
        .child(icon_svg(
            Icon::ArrowRight,
            14.,
            if nav_state.can_go_forward {
                theme.foreground
            } else {
                theme.muted
            },
        ));

    let is_loading = nav_state.is_loading;
    let reload_stop_button = div()
        .id("topbar-nav-reload")
        .role(Role::Button)
        .aria_label(nav_state.reload_button_label())
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(hover_bg)))
        .tooltip(keybind_tooltip(
            nav_state.reload_button_label(),
            Some(nav_state.reload_button_shortcut()),
            theme,
        ))
        .on_click(cx.listener(move |this, _, window, cx| {
            if is_loading {
                this.stop_active_tab(window, cx);
            } else {
                this.reload_active_tab(window, cx);
            }
        }))
        .child(icon_svg(
            if is_loading {
                Icon::Close
            } else {
                Icon::Reload
            },
            14.,
            if is_loading {
                theme.accent
            } else {
                theme.foreground
            },
        ));

    let nav_cluster = div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(2.))
        .child(back_button)
        .child(forward_button)
        .child(reload_stop_button);

    let archive_color = if archive_open {
        theme.accent
    } else {
        theme.muted
    };
    let archive_trigger = div()
        .id("topbar-archive-toggle")
        .role(Role::Button)
        .aria_label("Archive")
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(hover_bg)))
        .tooltip(keybind_tooltip("Archive", Some("Ctrl H"), theme))
        .on_click(cx.listener(|this, _, window, cx| {
            this.toggle_overlay(OverlayKind::Archive, window, cx);
        }))
        .child(if ctrl_hints_visible {
            ctrl_hint_chip("H", theme).into_any_element()
        } else {
            icon_svg(Icon::Archive, 15., archive_color).into_any_element()
        });

    let overview_color = if overview_open {
        theme.accent
    } else {
        theme.muted
    };
    let overview_trigger = div()
        .id("topbar-overview-toggle")
        .role(Role::Button)
        .aria_label("Tab Overview")
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(hover_bg)))
        .tooltip(keybind_tooltip("Tab overview", Some("Ctrl ⇧ A"), theme))
        .on_click(cx.listener(|this, _, window, cx| {
            this.toggle_overlay(OverlayKind::TabOverview, window, cx);
        }))
        .child(if ctrl_hints_visible {
            ctrl_hint_chip("⇧A", theme).into_any_element()
        } else {
            icon_svg(Icon::Overview, 15., overview_color).into_any_element()
        });

    let left_edge = div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(TOP_BAR_GAP))
        .child(rail_toggle)
        .when(show_topbar_workspace_chip, |cluster| {
            cluster.child(
                div()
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
                    .text_size(px(theme.text_meta()))
                    .when(workspace_open, |b| b.bg(rgb(hover_bg)))
                    .text_color(rgb(if workspace_open || is_private_workspace {
                        theme.accent
                    } else {
                        theme.foreground
                    }))
                    .hover(move |s| s.bg(rgb(hover_bg)))
                    .tooltip(keybind_tooltip("Switch workspace", Some("Ctrl ⇧ J"), theme))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.open_workspace_context_menu(
                                f32::from(event.position.x),
                                f32::from(event.position.y),
                                window,
                                cx,
                            );
                        }),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_overlay(OverlayKind::WorkspaceDropdown, window, cx)
                    }))
                    .child(icon_svg(
                        if is_private_workspace {
                            Icon::PrivateMask
                        } else {
                            workspace_icon(workspace_icon_key)
                        },
                        13.,
                        if workspace_open || is_private_workspace {
                            theme.accent
                        } else {
                            theme.muted
                        },
                    ))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(workspace_chip_text),
                    )
                    .child(icon_svg(Icon::ChevronDown, 12., theme.muted)),
            )
        })
        .when(!rail_open, |cluster| {
            cluster.child(archive_trigger).child(overview_trigger)
        });

    let left_cluster = div()
        .flex_1()
        .flex_basis(px(0.))
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(TOP_BAR_GAP))
        .child(left_edge)
        .child(nav_cluster);

    // Leading identity/security badge inside the Origin Pill also serves as the
    // accessible "Page details" trigger (`scripts/a11y-smoke` + site-info UX).
    let (badge_icon, badge_color) = match origin.security {
        OriginSecurity::Insecure => (Icon::Alert, theme.danger),
        OriginSecurity::Secure => (Icon::Lock, theme.muted),
        OriginSecurity::LocalHttp => (Icon::Globe, theme.muted),
        OriginSecurity::Internal | OriginSecurity::Blank => (Icon::InternalPage, theme.muted),
    };
    let insecure_tint: Hsla = Hsla::from(rgb(theme.danger)).opacity(0.15);
    let warning_tint: Hsla = Hsla::from(rgb(theme.warning)).opacity(0.16);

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
        .when(insecure, |b| b.bg(insecure_tint))
        .text_color(rgb(badge_color))
        .hover(move |s| s.bg(rgb(hover_bg)))
        .tooltip(keybind_tooltip("Page details", Some("Ctrl ⇧ D"), theme))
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
        .child(icon_svg(badge_icon, 13., badge_color))
        .when(insecure, |b| {
            b.child(
                div()
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Not secure"),
            )
        });

    let pill_border = if invalid {
        rgb(theme.warning)
    } else if editing {
        rgb(theme.accent)
    } else if insecure {
        rgb(theme.danger)
    } else {
        rgb(theme.hairline)
    };

    let reader_color = if reader_active {
        theme.accent
    } else {
        theme.muted
    };

    let origin_pill = div()
        .id("origin-pill-shell")
        .w(px(520.))
        .max_w(px(560.))
        .min_w(px(140.))
        .flex_shrink(1.)
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .px(px(6.))
        .rounded(px(5.))
        .flex()
        .items_center()
        .gap(px(5.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(pill_border)
        .text_size(px(theme.text_meta()))
        .when(!editing, |pill| {
            pill.on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_origin_context_menu(
                        f32::from(event.position.x),
                        f32::from(event.position.y),
                        window,
                        cx,
                    );
                }),
            )
        })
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
                        .font_family(theme.font_mono.clone())
                        .text_size(px(10.))
                        .text_color(rgb(if invalid { theme.warning } else { theme.muted }))
                        .child(if invalid { "!" } else { "Enter" }),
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
                        .tooltip(keybind_tooltip("Focus address", Some("Ctrl L"), theme))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.begin_address_edit(window, cx);
                        }))
                        .when(!scheme.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .text_color(rgb(if insecure {
                                        theme.danger
                                    } else {
                                        theme.muted
                                    }))
                                    .child(scheme),
                            )
                        })
                        .child(
                            div()
                                .flex_none()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if origin.security == OriginSecurity::Blank {
                                    theme.muted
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
                                    .text_color(rgb(theme.muted))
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
                            .px(px(4.))
                            .rounded(px(3.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .bg(warning_tint)
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .tooltip(keybind_tooltip("Shield lowered on this site", None, theme))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_right_panel_tab(PanelTab::About, window, cx);
                            }))
                            .child(icon_svg(Icon::ShieldOff, 13., theme.warning)),
                    )
                })
                .when(active_zoom_percent != 100, |pill| {
                    let zoom_text = format!("{active_zoom_percent}%");
                    pill.child(
                        div()
                            .id("origin-zoom-pill")
                            .role(Role::Button)
                            .aria_label(format!("Page zoom {zoom_text}, click to reset"))
                            .flex_none()
                            .h(px(18.))
                            .px(px(5.))
                            .rounded(px(3.))
                            .bg(rgb(theme.wash))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .tooltip(keybind_tooltip("Reset zoom", Some("Ctrl 0"), theme))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.zoom_and_persist(None, cx);
                            }))
                            .child(
                                div()
                                    .font_family(theme.font_mono.clone())
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.accent))
                                    .child(zoom_text),
                            ),
                    )
                })
                .when(nav_state.is_loading, |pill| {
                    pill.child(icon_svg(Icon::Reload, 12., theme.accent))
                })
                .child(
                    div()
                        .id("origin-reader-toggle")
                        .role(Role::Button)
                        .aria_label(if reader_active {
                            "Back to live page"
                        } else {
                            "Open Reader Mode"
                        })
                        .flex_none()
                        .w(px(20.))
                        .h(px(18.))
                        .rounded(px(3.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .tooltip(keybind_tooltip(
                            if reader_active {
                                "Back to live page"
                            } else {
                                "Reader mode"
                            },
                            Some("Ctrl Alt R"),
                            theme,
                        ))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_reader_mode(window, cx);
                        }))
                        .child(icon_svg(Icon::Reader, 14., reader_color)),
                )
                .when_some(styler_font.filter(|_| !reader_active), |pill, family| {
                    pill.child(
                        div()
                            .id("origin-styler-font")
                            .role(Role::Button)
                            .aria_label(format!(
                                "Styler typeface · {} · switch to {}",
                                family.label(),
                                family.next().label()
                            ))
                            .cursor_pointer()
                            .flex_none()
                            .h(px(18.))
                            .px(px(5.))
                            .rounded(px(3.))
                            .flex()
                            .items_center()
                            .text_size(px(11.))
                            .text_color(rgb(theme.secondary))
                            .bg(rgb(theme.wash))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .tooltip(keybind_tooltip(
                                "Cycle typeface · Sans / Serif / Mono",
                                None,
                                theme,
                            ))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.cycle_typeface(window, cx)),
                            )
                            .child(family.label()),
                    )
                })
                .child(
                    div()
                        .id("origin-styler-toggle")
                        .role(Role::Button)
                        .aria_label(if styler_active {
                            "Disable Styler"
                        } else {
                            "Enable Styler"
                        })
                        .flex_none()
                        .w(px(20.))
                        .h(px(18.))
                        .rounded(px(3.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .tooltip(keybind_tooltip(
                            if styler_active {
                                "Disable Styler"
                            } else {
                                "Enable Styler"
                            },
                            None,
                            theme,
                        ))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, window, cx| this.toggle_styler(window, cx)))
                        .child(icon_svg(
                            Icon::Palette,
                            14.,
                            if styler_active {
                                theme.accent
                            } else {
                                theme.muted
                            },
                        )),
                )
            }
        });

    let search_color = if palette_open {
        theme.accent
    } else {
        theme.muted
    };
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
        .hover(move |s| s.bg(rgb(hover_bg)))
        .tooltip(keybind_tooltip("Command palette", Some("Ctrl K"), theme))
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_command_palette(false, window, cx);
        }))
        .child(if ctrl_hints_visible {
            ctrl_hint_chip("K", theme).into_any_element()
        } else {
            icon_svg(Icon::Search, 15., search_color).into_any_element()
        });

    let right_icon_color = if right_panel_open {
        theme.accent
    } else {
        theme.muted
    };
    let right_panel_toggle = div()
        .id("right-panel-toggle")
        .role(Role::Button)
        .aria_label("Toggle right panel")
        .relative()
        .flex_none()
        .w(px(TOP_BAR_BUTTON_WIDTH))
        .h(px(TOP_BAR_BUTTON_HEIGHT))
        .rounded(px(4.))
        .when(right_panel_open, |b| b.bg(rgb(hover_bg)))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(hover_bg)))
        .tooltip(keybind_tooltip("Right panel", Some("Ctrl Alt B"), theme))
        .on_click(cx.listener(|this, _, window, cx| this.toggle_right_panel(window, cx)))
        .child(icon_svg(Icon::PanelRight, 15., right_icon_color))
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

    let right_cluster = div()
        .flex_1()
        .flex_basis(px(0.))
        .min_w_0()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(TOP_BAR_GAP))
        .when_some(audio_pill, |cluster, pill| {
            let icon = if pill.any_unmuted {
                Icon::VolumeOn
            } else {
                Icon::VolumeMuted
            };
            let color = if pill.any_unmuted {
                theme.accent
            } else {
                theme.muted
            };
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
                    .gap(px(3.))
                    .cursor_pointer()
                    .text_size(px(theme.text_meta()))
                    .when(media_popover_open, |b| b.bg(rgb(hover_bg)))
                    .border_1()
                    .border_color(rgb(if media_popover_open {
                        theme.accent
                    } else {
                        theme.hairline
                    }))
                    .text_color(rgb(color))
                    .hover(move |s| s.bg(rgb(hover_bg)))
                    .tooltip(keybind_tooltip("Mute tab", Some("Alt ⇧ M"), theme))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_overlay(OverlayKind::MediaPopover, window, cx);
                    }))
                    .child(icon_svg(icon, 14., color))
                    .when(pill.audible_count > 1, |el| {
                        el.child(pill.audible_count.to_string())
                    }),
            )
        })
        .when(restart_available, |cluster| {
            cluster.child(
                div()
                    .id("restart-available")
                    .text_color(rgb(theme.accent))
                    .text_size(px(theme.text_meta()))
                    .child("Update ready")
                    .role(Role::Button)
                    .cursor_pointer()
                    .tooltip(keybind_tooltip(
                        "Quit and keep all windows, then reopen to update",
                        None,
                        theme,
                    ))
                    .on_click(cx.listener(|shell, _, window, cx| shell.quit_and_save(window, cx))),
            )
        })
        .when_some(download_pill, |cluster, pill| {
            let is_active_dl = pill.active_count > 0;
            let color = if is_active_dl {
                theme.accent
            } else {
                theme.success
            };
            let compact_text = if is_active_dl {
                match pill.aggregate_percent {
                    Some(p) if pill.active_count == 1 => format!("{p}%"),
                    Some(p) => format!("{} · {p}%", pill.active_count),
                    None if pill.active_count > 1 => pill.active_count.to_string(),
                    None => String::new(),
                }
            } else if pill.completed_count > 1 {
                pill.completed_count.to_string()
            } else {
                String::new()
            };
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
                    .gap(px(4.))
                    .cursor_pointer()
                    .text_size(px(theme.text_meta()))
                    .font_weight(FontWeight::MEDIUM)
                    .when(downloads_panel_open, |b| b.bg(rgb(hover_bg)))
                    .border_1()
                    .border_color(rgb(if downloads_panel_open || is_active_dl {
                        theme.accent
                    } else {
                        theme.hairline
                    }))
                    .text_color(rgb(color))
                    .hover(move |s| s.bg(rgb(hover_bg)))
                    .tooltip(keybind_tooltip("Downloads", Some("Ctrl J"), theme))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_right_panel_downloads(window, cx);
                    }))
                    .child(icon_svg(
                        if is_active_dl {
                            Icon::Download
                        } else {
                            Icon::Check
                        },
                        13.,
                        color,
                    ))
                    .when(!compact_text.is_empty(), |el| el.child(compact_text)),
            )
        })
        .children(pinned_extensions.into_iter().enumerate().map(|(idx, ext)| {
            let ext_id = ext.id.clone();
            let ext_name = ext.name.clone();
            let ext_popup = ext.popup_url.clone();
            let short = ext.short_label.clone();
            let color = if ext.enabled {
                theme.foreground
            } else {
                theme.muted
            };
            div()
                .id(("topbar-pinned-ext", idx))
                .role(Role::Button)
                .aria_label(format!("Extension: {ext_name}"))
                .flex_none()
                .h(px(TOP_BAR_BUTTON_HEIGHT))
                .px(px(5.))
                .rounded(px(4.))
                .border_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(3.))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover_bg)))
                .tooltip(keybind_tooltip(ext_name, None, theme))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.activate_pinned_extension(&ext_id, ext_popup.as_deref(), window, cx);
                }))
                .child(icon_svg(
                    Icon::Puzzle,
                    12.,
                    if ext.enabled {
                        theme.accent
                    } else {
                        theme.muted
                    },
                ))
                .child(
                    div()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(10.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(color))
                        .child(short),
                )
        }))
        .child(search_trigger)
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
        .border_color(rgb(theme.hairline))
        .child(left_cluster)
        .child(origin_pill)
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

    #[test]
    fn topbar_nav_state_tracks_live_cef_navigation_and_preserves_30px_symmetry() {
        assert_eq!(TOP_BAR_HEIGHT, 30.0);

        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Web(Route::Journal), None);
        let vid = ctrl.active_view_id().unwrap();

        let initial = TopbarNavState::from_controller(&ctrl);
        assert!(!initial.can_go_back);
        assert!(!initial.can_go_forward);
        assert!(!initial.is_loading);
        assert_eq!(initial.reload_button_label(), "Reload");
        assert_eq!(initial.reload_button_shortcut(), "Ctrl+R");

        // Live CEF loading state updates back, forward, and Reload -> Stop toggle.
        ctrl.on_cef_loading_state(vid, true, true, false);
        let loading = TopbarNavState::from_controller(&ctrl);
        assert!(loading.can_go_back);
        assert!(!loading.can_go_forward);
        assert!(loading.is_loading);
        assert_eq!(loading.reload_button_label(), "Stop");
        assert_eq!(loading.reload_button_shortcut(), "Esc");

        // Stopping load emits StopCefView and clears loading flag cleanly.
        let stop_fx = ctrl.stop_load_active().unwrap();
        assert_eq!(
            stop_fx,
            vec![crate::shell::cef_engine::EngineEffect::StopCefView { view_id: vid }]
        );
        let stopped = TopbarNavState::from_controller(&ctrl);
        assert!(!stopped.is_loading);
        assert!(stopped.can_go_back);

        // Finished navigation with both back and forward enabled.
        ctrl.on_cef_loading_state(vid, false, true, true);
        let ready = TopbarNavState::from_controller(&ctrl);
        assert!(ready.can_go_back);
        assert!(ready.can_go_forward);
        assert!(!ready.is_loading);
        assert_eq!(ready.reload_button_label(), "Reload");
    }
}

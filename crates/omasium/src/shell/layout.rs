//! Pixel-stable 30 px top chrome bar, resizable T3-style Right Panel (`280–520 px`),
//! `Ctrl+Alt+E` Maximize/Restore geometry, and dock-vs-overlay rules with 32 px
//! hysteresis (`BWB-1497`, `BWB-1512`, `BWB-1513`, `docs/right-panel.md` §1, §2 & §5).
//!
//! Pure geometry logic decoupled from GPUI handles so zero-jump spatial invariants,
//! resize clamping, hysteresis bands, split-pane thresholds, and maximize/restore
//! behavior are exhaustively verified in unit tests.

use omasium::geometry::PageBounds;
use omasium_config::PanelDockMode;

/// Exact fixed height of the unified top chrome bar spanning the full window width.
pub const TOP_BAR_HEIGHT: f32 = 30.0;

/// Default width of the collapsible vertical left rail (`docs/right-panel.md`).
pub const RAIL_WIDTH: f32 = 232.0;

/// Minimum resizable width of the vertical left tab rail.
pub const RAIL_MIN_WIDTH: f32 = 160.0;

/// Maximum resizable width of the vertical left tab rail.
pub const RAIL_MAX_WIDTH: f32 = 440.0;

/// Default width of the collapsible T3-style right panel (`docs/right-panel.md` §2).
pub const RIGHT_PANEL_WIDTH: f32 = 300.0;

/// Minimum resizable width of the right panel drawer (`docs/right-panel.md` §2).
pub const RIGHT_PANEL_MIN_WIDTH: f32 = 280.0;

/// Maximum resizable width of the right panel drawer (`docs/right-panel.md` §2).
pub const RIGHT_PANEL_MAX_WIDTH: f32 = 520.0;

/// Comfortable default width suggested when switching to the `Agent` terminal tab.
pub const RIGHT_PANEL_AGENT_WIDTH: f32 = 400.0;

/// Minimum remaining page width required to dock the right panel beside a
/// single-pane page rather than overlaying it (`docs/right-panel.md` §5).
pub const MIN_DOCKED_PAGE_WIDTH: f32 = 720.0;

/// Minimum width each pane must keep to dock the right panel beside a 2-pane
/// split tab (`docs/right-panel.md` §5).
pub const MIN_SPLIT_PANE_WIDTH: f32 = 560.0;

/// Hysteresis band (px) preventing Hyprland resize flapping across the dock/overlay
/// threshold (`docs/right-panel.md` §5).
pub const DOCK_HYSTERESIS_PX: f32 = 32.0;

/// Window width threshold at or below which the left rail also becomes an overlay
/// so ultra-narrow tiles preserve readable page space (`docs/right-panel.md` §5).
pub const ULTRA_NARROW_WINDOW_WIDTH: f32 = 600.0;

/// Horizontal padding inside the 30 px top chrome bar.
pub const TOP_BAR_PADDING_X: f32 = 6.0;

/// Fixed button dimensions inside the 30 px top chrome bar.
pub const TOP_BAR_BUTTON_WIDTH: f32 = 24.0;
pub const TOP_BAR_BUTTON_HEIGHT: f32 = 22.0;
pub const TOP_BAR_GAP: f32 = 6.0;

/// Clamp a requested left-rail width into `160..=440 px`, falling back to the
/// `232 px` default on non-finite input.
#[must_use]
pub fn clamp_rail_width(width: f32) -> f32 {
    if !width.is_finite() {
        return RAIL_WIDTH;
    }
    width.round().clamp(RAIL_MIN_WIDTH, RAIL_MAX_WIDTH)
}

/// Clamp a requested right-panel drawer width into `280..=520 px`, falling back
/// to the 300 px default on non-finite input.
#[must_use]
pub fn clamp_right_panel_width(width: f32) -> f32 {
    if !width.is_finite() {
        return RIGHT_PANEL_WIDTH;
    }
    width
        .round()
        .clamp(RIGHT_PANEL_MIN_WIDTH, RIGHT_PANEL_MAX_WIDTH)
}

/// Logical rectangle used to assert pixel-exact chrome positions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Configurable placement of the Vivaldi-style workspace switcher (`docs/right-panel.md`).
///
/// Defaults to [`Self::RailTop`] so the top-left 30 px chrome bar stays clean
/// (`[◧]` alone when expanded, quiet `shell ▾` chip beside `[◧]` only while folded).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkspaceSwitcherPlacement {
    #[default]
    RailTop,
    Topbar,
    RailBottom,
}

impl WorkspaceSwitcherPlacement {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rail_top" | "rail-top" | "top" => Some(Self::RailTop),
            "topbar" | "top_bar" | "top-bar" => Some(Self::Topbar),
            "rail_bottom" | "rail-bottom" | "bottom" => Some(Self::RailBottom),
            _ => None,
        }
    }

    #[must_use]
    pub fn from_env() -> Self {
        std::env::var("OMASIUM_WORKSPACE_SWITCHER")
            .ok()
            .and_then(|v| Self::parse(&v))
            .unwrap_or_default()
    }
}

/// How a side surface (left rail or right panel) is currently presented.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelPresentation {
    #[default]
    Closed,
    Docked,
    Overlay,
    /// Right panel expanded across the full content width beside the left rail (`Ctrl+Alt+E`).
    Maximized,
}

impl PanelPresentation {
    #[must_use]
    pub const fn is_open(self) -> bool {
        !matches!(self, Self::Closed)
    }
}

/// Which overlay wins when an ultra-narrow tile (`<= 600 px`) has both rail and
/// right panel toggled open (`docs/right-panel.md` §5: at most one overlay open).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UltraNarrowSide {
    #[default]
    RightPanel,
    LeftRail,
}

/// Inputs to [`compute_chrome_layout`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeLayoutInput {
    pub window_width: f32,
    pub window_height: f32,
    pub rail_open: bool,
    pub rail_width: f32,
    pub right_panel_open: bool,
    pub right_panel_width: f32,
    pub right_panel_maximized: bool,
    pub panel_dock_mode: PanelDockMode,
    /// Previous settled right-panel presentation used to apply 32 px hysteresis.
    pub previous_right_presentation: PanelPresentation,
    /// True when a 2-pane split tab is active (docking requires `>= 560 px` per pane).
    pub split_pane_active: bool,
    pub fullscreen: bool,
    /// When in fullscreen (`F11`), `Ctrl+L` temporarily reveals the 30 px top bar.
    pub fullscreen_bar_revealed: bool,
    /// When `window_width <= 600 px` and both panels are requested open, only this overlay displays.
    pub ultra_narrow_active_side: UltraNarrowSide,
}

impl Default for ChromeLayoutInput {
    fn default() -> Self {
        Self {
            window_width: 1160.0,
            window_height: 720.0,
            rail_open: true,
            rail_width: RAIL_WIDTH,
            right_panel_open: false,
            right_panel_width: RIGHT_PANEL_WIDTH,
            right_panel_maximized: false,
            panel_dock_mode: PanelDockMode::Auto,
            previous_right_presentation: PanelPresentation::Closed,
            split_pane_active: false,
            fullscreen: false,
            fullscreen_bar_revealed: false,
            ultra_narrow_active_side: UltraNarrowSide::RightPanel,
        }
    }
}

/// Authoritative spatial layout for the top chrome bar, left rail, right panel,
/// and web page viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeLayout {
    pub top_bar_visible: bool,
    pub top_bar_height: f32,
    /// Exact coordinates of the `◧` left-rail toggle in the top chrome bar.
    pub rail_toggle_rect: ChromeRect,
    /// Exact x-coordinate of the workspace/profile chip in the top chrome bar.
    pub workspace_chip_x: f32,
    /// Exact coordinates of the `◨` right-panel toggle pinned alone on the far right.
    pub right_panel_toggle_rect: ChromeRect,
    pub rail_presentation: PanelPresentation,
    pub right_panel_presentation: PanelPresentation,
    /// Horizontal width consumed by docked left chrome (0 when closed or overlay).
    pub docked_left_width: f32,
    /// Effective rendered width of the left rail (`0` when closed, clamped `160..=440`
    /// when docked or overlay).
    pub effective_rail_width: f32,
    /// Horizontal width consumed by docked right chrome (strictly 0 when closed, overlay, or maximized).
    pub docked_right_width: f32,
    /// Effective rendered width of the right panel (`0` when closed, clamped `280..=520`
    /// when docked/overlay, full content width beside left rail when maximized).
    pub effective_right_panel_width: f32,
    /// Exact rendered rectangle of the right panel when open (`None` when closed).
    pub right_panel_rect: Option<ChromeRect>,
    /// Resulting web page slot bounds in logical window coordinates.
    pub page_bounds: PageBounds,
}

/// Resolve Docked vs. Overlay for an open, non-maximized right panel with 32 px
/// hysteresis and `panel.dock = "overlay"` override (`docs/right-panel.md` §5).
#[must_use]
pub fn resolve_right_panel_dock_or_overlay(
    remaining_if_docked: f32,
    panel_dock_mode: PanelDockMode,
    previous: PanelPresentation,
    split_pane_active: bool,
) -> PanelPresentation {
    if panel_dock_mode == PanelDockMode::Overlay {
        return PanelPresentation::Overlay;
    }

    let threshold = if split_pane_active {
        MIN_SPLIT_PANE_WIDTH * 2.0
    } else {
        MIN_DOCKED_PAGE_WIDTH
    };

    match previous {
        PanelPresentation::Docked => {
            if remaining_if_docked < threshold - DOCK_HYSTERESIS_PX {
                PanelPresentation::Overlay
            } else {
                PanelPresentation::Docked
            }
        }
        PanelPresentation::Overlay => {
            if remaining_if_docked >= threshold + DOCK_HYSTERESIS_PX {
                PanelPresentation::Docked
            } else {
                PanelPresentation::Overlay
            }
        }
        PanelPresentation::Closed | PanelPresentation::Maximized => {
            if remaining_if_docked >= threshold {
                PanelPresentation::Docked
            } else {
                PanelPresentation::Overlay
            }
        }
    }
}

/// Compute the pixel-stable layout of the 30 px top bar, collapsible left rail,
/// collapsible/resizable/maximizable right panel, and page viewport.
#[must_use]
pub fn compute_chrome_layout(input: ChromeLayoutInput) -> ChromeLayout {
    let win_w = input.window_width.max(1.0);
    let win_h = input.window_height.max(1.0);
    let rail_width = clamp_rail_width(input.rail_width);
    let panel_width = clamp_right_panel_width(input.right_panel_width);

    let top_bar_visible = !input.fullscreen || input.fullscreen_bar_revealed;
    let top_bar_height = if top_bar_visible { TOP_BAR_HEIGHT } else { 0.0 };
    let content_height = (win_h - top_bar_height).max(1.0);

    let button_y = ((TOP_BAR_HEIGHT - TOP_BAR_BUTTON_HEIGHT) * 0.5).floor();
    let rail_toggle_rect = ChromeRect {
        x: TOP_BAR_PADDING_X,
        y: button_y,
        width: TOP_BAR_BUTTON_WIDTH,
        height: TOP_BAR_BUTTON_HEIGHT,
    };
    let workspace_chip_x = rail_toggle_rect.x + rail_toggle_rect.width + TOP_BAR_GAP;
    let right_panel_toggle_rect = ChromeRect {
        x: (win_w - TOP_BAR_PADDING_X - TOP_BAR_BUTTON_WIDTH).max(0.0),
        y: button_y,
        width: TOP_BAR_BUTTON_WIDTH,
        height: TOP_BAR_BUTTON_HEIGHT,
    };

    let ultra_narrow = win_w <= ULTRA_NARROW_WINDOW_WIDTH;

    let mut rail_presentation = if input.fullscreen || !input.rail_open {
        PanelPresentation::Closed
    } else if ultra_narrow {
        PanelPresentation::Overlay
    } else {
        PanelPresentation::Docked
    };

    let docked_left_width = if rail_presentation == PanelPresentation::Docked {
        rail_width
    } else {
        0.0
    };

    let mut right_panel_presentation = if input.fullscreen || !input.right_panel_open {
        PanelPresentation::Closed
    } else if input.right_panel_maximized {
        PanelPresentation::Maximized
    } else {
        let remaining_if_docked = win_w - docked_left_width - panel_width;
        resolve_right_panel_dock_or_overlay(
            remaining_if_docked,
            input.panel_dock_mode,
            input.previous_right_presentation,
            input.split_pane_active,
        )
    };

    // Ultra-narrow invariant (`docs/right-panel.md` §5): at most one overlay stays open at a time.
    if ultra_narrow
        && rail_presentation == PanelPresentation::Overlay
        && right_panel_presentation == PanelPresentation::Overlay
    {
        match input.ultra_narrow_active_side {
            UltraNarrowSide::RightPanel => rail_presentation = PanelPresentation::Closed,
            UltraNarrowSide::LeftRail => right_panel_presentation = PanelPresentation::Closed,
        }
    }

    let effective_rail_width = match rail_presentation {
        PanelPresentation::Closed => 0.0,
        PanelPresentation::Docked => rail_width,
        PanelPresentation::Overlay | PanelPresentation::Maximized => rail_width.min(win_w),
    };

    let docked_right_width = if right_panel_presentation == PanelPresentation::Docked {
        panel_width
    } else {
        0.0
    };

    let (effective_right_panel_width, right_panel_rect) = match right_panel_presentation {
        PanelPresentation::Closed => (0.0, None),
        PanelPresentation::Docked => (
            panel_width,
            Some(ChromeRect {
                x: (win_w - panel_width).max(docked_left_width),
                y: top_bar_height,
                width: panel_width,
                height: content_height,
            }),
        ),
        PanelPresentation::Overlay => {
            let clamped = panel_width.min(win_w);
            (
                clamped,
                Some(ChromeRect {
                    x: (win_w - clamped).max(0.0),
                    y: top_bar_height,
                    width: clamped,
                    height: content_height,
                }),
            )
        }
        PanelPresentation::Maximized => {
            let max_w = (win_w - docked_left_width).max(1.0);
            (
                max_w,
                Some(ChromeRect {
                    x: docked_left_width,
                    y: top_bar_height,
                    width: max_w,
                    height: content_height,
                }),
            )
        }
    };

    let page_bounds = PageBounds::new(
        docked_left_width,
        top_bar_height,
        (win_w - docked_left_width - docked_right_width).max(1.0),
        content_height,
    );

    ChromeLayout {
        top_bar_visible,
        top_bar_height,
        rail_toggle_rect,
        workspace_chip_x,
        right_panel_toggle_rect,
        rail_presentation,
        right_panel_presentation,
        docked_left_width,
        effective_rail_width,
        docked_right_width,
        effective_right_panel_width,
        right_panel_rect,
        page_bounds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_left_rail_causes_zero_button_travel_and_zero_vertical_page_shift() {
        let open = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1512.0,
            window_height: 982.0,
            rail_open: true,
            right_panel_open: false,
            ..Default::default()
        });
        let folded = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1512.0,
            window_height: 982.0,
            rail_open: false,
            right_panel_open: false,
            ..Default::default()
        });

        assert_eq!(open.top_bar_height, 30.0);
        assert_eq!(folded.top_bar_height, 30.0);
        assert_eq!(open.rail_toggle_rect, folded.rail_toggle_rect);
        assert_eq!(open.workspace_chip_x, folded.workspace_chip_x);
        assert_eq!(open.right_panel_toggle_rect, folded.right_panel_toggle_rect);
        assert_eq!(open.page_bounds.y, 30.0);
        assert_eq!(folded.page_bounds.y, 30.0);
        assert_eq!(open.page_bounds.height, folded.page_bounds.height);
        assert_eq!(open.docked_left_width, RAIL_WIDTH);
        assert_eq!(folded.docked_left_width, 0.0);
        assert_eq!(open.docked_right_width, 0.0);
        assert_eq!(folded.docked_right_width, 0.0);
        assert_eq!(open.effective_right_panel_width, 0.0);
        assert!(open.right_panel_rect.is_none());
        assert_eq!(open.page_bounds.x, 232.0);
        assert_eq!(folded.page_bounds.x, 0.0);
        assert_eq!(folded.page_bounds.width, 1512.0);
    }

    #[test]
    fn right_panel_docks_when_page_keeps_720px_and_overlays_on_narrow_tiles() {
        // 1512 - 232 - 300 = 980 >= 720 -> docks cleanly.
        let wide = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1512.0,
            window_height: 982.0,
            rail_open: true,
            right_panel_open: true,
            ..Default::default()
        });
        assert_eq!(wide.right_panel_presentation, PanelPresentation::Docked);
        assert_eq!(wide.docked_right_width, RIGHT_PANEL_WIDTH);
        assert_eq!(wide.page_bounds.width, 980.0);

        // 750 px Hyprland half-tile -> 750 - 300 = 450 < 720 -> overlays with 0 px page reflow.
        let narrow_closed = compute_chrome_layout(ChromeLayoutInput {
            window_width: 750.0,
            window_height: 900.0,
            rail_open: false,
            right_panel_open: false,
            ..Default::default()
        });
        let narrow_open = compute_chrome_layout(ChromeLayoutInput {
            window_width: 750.0,
            window_height: 900.0,
            rail_open: false,
            right_panel_open: true,
            ..Default::default()
        });
        assert_eq!(
            narrow_open.right_panel_presentation,
            PanelPresentation::Overlay
        );
        assert_eq!(narrow_open.docked_right_width, 0.0);
        assert_eq!(narrow_open.page_bounds, narrow_closed.page_bounds);
    }

    #[test]
    fn dock_vs_overlay_applies_32px_hysteresis_and_overlay_override() {
        // Fresh open right at 720 px remaining (1020 - 300 = 720) -> Docked.
        let at_edge = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1020.0,
            rail_open: false,
            right_panel_open: true,
            previous_right_presentation: PanelPresentation::Closed,
            ..Default::default()
        });
        assert_eq!(at_edge.right_panel_presentation, PanelPresentation::Docked);

        // Resizing down into the hysteresis band (remaining = 700, >= 720 - 32 = 688)
        // keeps Docked without flapping.
        let inside_band_down = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1000.0,
            rail_open: false,
            right_panel_open: true,
            previous_right_presentation: PanelPresentation::Docked,
            ..Default::default()
        });
        assert_eq!(
            inside_band_down.right_panel_presentation,
            PanelPresentation::Docked
        );

        // Dropping below 688 (remaining = 687) switches cleanly to Overlay.
        let below_band = compute_chrome_layout(ChromeLayoutInput {
            window_width: 987.0,
            rail_open: false,
            right_panel_open: true,
            previous_right_presentation: PanelPresentation::Docked,
            ..Default::default()
        });
        assert_eq!(
            below_band.right_panel_presentation,
            PanelPresentation::Overlay
        );

        // Growing back into the hysteresis band (remaining = 740, < 720 + 32 = 752)
        // stays Overlay without flapping.
        let inside_band_up = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1040.0,
            rail_open: false,
            right_panel_open: true,
            previous_right_presentation: PanelPresentation::Overlay,
            ..Default::default()
        });
        assert_eq!(
            inside_band_up.right_panel_presentation,
            PanelPresentation::Overlay
        );

        // Growing to >= 752 (remaining = 752) docks again cleanly.
        let above_band = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1052.0,
            rail_open: false,
            right_panel_open: true,
            previous_right_presentation: PanelPresentation::Overlay,
            ..Default::default()
        });
        assert_eq!(
            above_band.right_panel_presentation,
            PanelPresentation::Docked
        );

        // `panel.dock = "overlay"` forces Overlay even on a wide 1600 px window.
        let forced_overlay = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1600.0,
            rail_open: true,
            right_panel_open: true,
            panel_dock_mode: PanelDockMode::Overlay,
            ..Default::default()
        });
        assert_eq!(
            forced_overlay.right_panel_presentation,
            PanelPresentation::Overlay
        );
        assert_eq!(forced_overlay.docked_right_width, 0.0);
    }

    #[test]
    fn split_pane_docking_requires_560px_per_pane() {
        // 1512 - 232 - 300 = 980 = 490 px/pane < 560 -> Overlay with rail open.
        let rail_open = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1512.0,
            rail_open: true,
            right_panel_open: true,
            split_pane_active: true,
            ..Default::default()
        });
        assert_eq!(
            rail_open.right_panel_presentation,
            PanelPresentation::Overlay
        );

        // Folding rail: 1512 - 300 = 1212 = 606 px/pane >= 560 -> Docks!
        let rail_folded = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1512.0,
            rail_open: false,
            right_panel_open: true,
            split_pane_active: true,
            ..Default::default()
        });
        assert_eq!(
            rail_folded.right_panel_presentation,
            PanelPresentation::Docked
        );
    }

    #[test]
    fn maximize_and_restore_and_resize_clamping_preserve_top_chrome_stability() {
        assert_eq!(clamp_right_panel_width(120.0), RIGHT_PANEL_MIN_WIDTH);
        assert_eq!(clamp_right_panel_width(420.0), 420.0);
        assert_eq!(clamp_right_panel_width(800.0), RIGHT_PANEL_MAX_WIDTH);
        assert_eq!(clamp_right_panel_width(f32::NAN), RIGHT_PANEL_WIDTH);

        let drawer = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1512.0,
            window_height: 982.0,
            rail_open: true,
            right_panel_open: true,
            right_panel_width: 380.0,
            right_panel_maximized: false,
            ..Default::default()
        });
        assert_eq!(drawer.right_panel_presentation, PanelPresentation::Docked);
        assert_eq!(drawer.effective_right_panel_width, 380.0);
        assert_eq!(drawer.docked_right_width, 380.0);

        let maximized = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1512.0,
            window_height: 982.0,
            rail_open: true,
            right_panel_open: true,
            right_panel_width: 380.0,
            right_panel_maximized: true,
            ..Default::default()
        });
        assert_eq!(
            maximized.right_panel_presentation,
            PanelPresentation::Maximized
        );
        assert_eq!(
            maximized.right_panel_rect,
            Some(ChromeRect {
                x: RAIL_WIDTH,
                y: TOP_BAR_HEIGHT,
                width: 1512.0 - RAIL_WIDTH,
                height: 982.0 - TOP_BAR_HEIGHT,
            })
        );
        assert_eq!(maximized.rail_toggle_rect, drawer.rail_toggle_rect);
        assert_eq!(
            maximized.right_panel_toggle_rect,
            drawer.right_panel_toggle_rect
        );
    }

    #[test]
    fn ultra_narrow_tiles_show_at_most_one_overlay_and_fullscreen_reveals_top_bar() {
        let ultra = compute_chrome_layout(ChromeLayoutInput {
            window_width: 580.0,
            window_height: 700.0,
            rail_open: true,
            right_panel_open: true,
            ultra_narrow_active_side: UltraNarrowSide::RightPanel,
            ..Default::default()
        });
        assert_eq!(ultra.rail_presentation, PanelPresentation::Closed);
        assert_eq!(ultra.right_panel_presentation, PanelPresentation::Overlay);
        assert_eq!(ultra.docked_left_width, 0.0);
        assert_eq!(ultra.docked_right_width, 0.0);

        let ultra_rail = compute_chrome_layout(ChromeLayoutInput {
            window_width: 580.0,
            window_height: 700.0,
            rail_open: true,
            right_panel_open: true,
            ultra_narrow_active_side: UltraNarrowSide::LeftRail,
            ..Default::default()
        });
        assert_eq!(ultra_rail.rail_presentation, PanelPresentation::Overlay);
        assert_eq!(
            ultra_rail.right_panel_presentation,
            PanelPresentation::Closed
        );

        let fs_hidden = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1280.0,
            window_height: 800.0,
            rail_open: true,
            right_panel_open: true,
            fullscreen: true,
            fullscreen_bar_revealed: false,
            ..Default::default()
        });
        assert!(!fs_hidden.top_bar_visible);
        assert_eq!(fs_hidden.top_bar_height, 0.0);
        assert_eq!(
            fs_hidden.page_bounds,
            PageBounds::new(0.0, 0.0, 1280.0, 800.0)
        );

        let fs_revealed = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1280.0,
            window_height: 800.0,
            rail_open: true,
            right_panel_open: true,
            fullscreen: true,
            fullscreen_bar_revealed: true,
            ..Default::default()
        });
        assert!(fs_revealed.top_bar_visible);
        assert_eq!(fs_revealed.top_bar_height, 30.0);
        assert_eq!(fs_revealed.page_bounds.y, 30.0);
    }

    #[test]
    fn left_rail_width_clamps_and_updates_page_bounds() {
        assert_eq!(clamp_rail_width(80.0), RAIL_MIN_WIDTH);
        assert_eq!(clamp_rail_width(310.4), 310.0);
        assert_eq!(clamp_rail_width(900.0), RAIL_MAX_WIDTH);
        assert_eq!(clamp_rail_width(f32::NAN), RAIL_WIDTH);

        let widened = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1440.0,
            window_height: 900.0,
            rail_open: true,
            rail_width: 340.0,
            ..Default::default()
        });
        assert_eq!(widened.docked_left_width, 340.0);
        assert_eq!(widened.effective_rail_width, 340.0);
        assert_eq!(
            widened.page_bounds,
            PageBounds::new(340.0, TOP_BAR_HEIGHT, 1100.0, 900.0 - TOP_BAR_HEIGHT)
        );
    }
}

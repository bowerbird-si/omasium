//! Pixel-stable 30 px top chrome bar and dock-vs-overlay layout geometry model
//! (`BWB-1497`, `docs/right-panel.md` §1 & §5).
//!
//! Pure geometry logic decoupled from GPUI handles so zero-jump spatial
//! invariants can be exhaustively verified in unit tests.

use omasium::geometry::PageBounds;

/// Exact fixed height of the unified top chrome bar spanning the full window width.
pub const TOP_BAR_HEIGHT: f32 = 30.0;

/// Default width of the collapsible vertical left rail (`docs/right-panel.md`).
pub const RAIL_WIDTH: f32 = 232.0;

/// Default width of the collapsible T3-style right panel (`docs/right-panel.md` §2).
pub const RIGHT_PANEL_WIDTH: f32 = 300.0;

/// Minimum remaining page width required to dock the right panel beside the page
/// rather than overlaying it (`docs/right-panel.md` §5).
pub const MIN_DOCKED_PAGE_WIDTH: f32 = 720.0;

/// Window width threshold at or below which the left rail also becomes an overlay
/// so ultra-narrow tiles preserve readable page space (`docs/right-panel.md` §5).
pub const ULTRA_NARROW_WINDOW_WIDTH: f32 = 600.0;

/// Horizontal padding inside the 30 px top chrome bar.
pub const TOP_BAR_PADDING_X: f32 = 6.0;

/// Fixed button dimensions inside the 30 px top chrome bar.
pub const TOP_BAR_BUTTON_WIDTH: f32 = 24.0;
pub const TOP_BAR_BUTTON_HEIGHT: f32 = 22.0;
pub const TOP_BAR_GAP: f32 = 6.0;

/// Logical rectangle used to assert pixel-exact chrome positions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// How a side surface (left rail or right panel) is currently presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelPresentation {
    Closed,
    Docked,
    Overlay,
}

/// Inputs to [`compute_chrome_layout`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeLayoutInput {
    pub window_width: f32,
    pub window_height: f32,
    pub rail_open: bool,
    pub right_panel_open: bool,
    pub fullscreen: bool,
    /// When in fullscreen (`F11`), `Ctrl+L` temporarily reveals the 30 px top bar.
    pub fullscreen_bar_revealed: bool,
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
    /// Horizontal width consumed by docked right chrome (strictly 0 when closed or overlay).
    pub docked_right_width: f32,
    /// Resulting web page slot bounds in logical window coordinates.
    pub page_bounds: PageBounds,
}

/// Compute the pixel-stable layout of the 30 px top bar, collapsible left rail,
/// collapsible right panel, and page viewport.
#[must_use]
pub fn compute_chrome_layout(input: ChromeLayoutInput) -> ChromeLayout {
    let win_w = input.window_width.max(1.0);
    let win_h = input.window_height.max(1.0);

    let top_bar_visible = !input.fullscreen || input.fullscreen_bar_revealed;
    let top_bar_height = if top_bar_visible { TOP_BAR_HEIGHT } else { 0.0 };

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

    let rail_presentation = if input.fullscreen || !input.rail_open {
        PanelPresentation::Closed
    } else if ultra_narrow {
        PanelPresentation::Overlay
    } else {
        PanelPresentation::Docked
    };

    let docked_left_width = if rail_presentation == PanelPresentation::Docked {
        RAIL_WIDTH
    } else {
        0.0
    };

    let right_panel_presentation = if input.fullscreen || !input.right_panel_open {
        PanelPresentation::Closed
    } else {
        let remaining_if_docked = win_w - docked_left_width - RIGHT_PANEL_WIDTH;
        if remaining_if_docked >= MIN_DOCKED_PAGE_WIDTH {
            PanelPresentation::Docked
        } else {
            PanelPresentation::Overlay
        }
    };

    let docked_right_width = if right_panel_presentation == PanelPresentation::Docked {
        RIGHT_PANEL_WIDTH
    } else {
        0.0
    };

    let page_bounds = PageBounds::new(
        docked_left_width,
        top_bar_height,
        (win_w - docked_left_width - docked_right_width).max(1.0),
        (win_h - top_bar_height).max(1.0),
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
        docked_right_width,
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
            fullscreen: false,
            fullscreen_bar_revealed: false,
        });
        let folded = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1512.0,
            window_height: 982.0,
            rail_open: false,
            right_panel_open: false,
            fullscreen: false,
            fullscreen_bar_revealed: false,
        });

        // Fixed 30 px top chrome bar in both states.
        assert_eq!(open.top_bar_height, 30.0);
        assert_eq!(folded.top_bar_height, 30.0);

        // 0 px button travel for ◧, workspace chip, and ◨•.
        assert_eq!(open.rail_toggle_rect, folded.rail_toggle_rect);
        assert_eq!(open.workspace_chip_x, folded.workspace_chip_x);
        assert_eq!(open.right_panel_toggle_rect, folded.right_panel_toggle_rect);

        // 0 px vertical page shift.
        assert_eq!(open.page_bounds.y, 30.0);
        assert_eq!(folded.page_bounds.y, 30.0);
        assert_eq!(open.page_bounds.height, folded.page_bounds.height);

        // Rail collapses cleanly from 232 px to 0 px; right chrome stays 0 px.
        assert_eq!(open.docked_left_width, RAIL_WIDTH);
        assert_eq!(folded.docked_left_width, 0.0);
        assert_eq!(open.docked_right_width, 0.0);
        assert_eq!(folded.docked_right_width, 0.0);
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
            fullscreen: false,
            fullscreen_bar_revealed: false,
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
            fullscreen: false,
            fullscreen_bar_revealed: false,
        });
        let narrow_open = compute_chrome_layout(ChromeLayoutInput {
            window_width: 750.0,
            window_height: 900.0,
            rail_open: false,
            right_panel_open: true,
            fullscreen: false,
            fullscreen_bar_revealed: false,
        });
        assert_eq!(
            narrow_open.right_panel_presentation,
            PanelPresentation::Overlay
        );
        assert_eq!(narrow_open.docked_right_width, 0.0);
        assert_eq!(narrow_open.page_bounds, narrow_closed.page_bounds);
    }

    #[test]
    fn ultra_narrow_tiles_overlay_left_rail_and_fullscreen_hides_and_reveals_top_bar() {
        let ultra = compute_chrome_layout(ChromeLayoutInput {
            window_width: 580.0,
            window_height: 700.0,
            rail_open: true,
            right_panel_open: false,
            fullscreen: false,
            fullscreen_bar_revealed: false,
        });
        assert_eq!(ultra.rail_presentation, PanelPresentation::Overlay);
        assert_eq!(ultra.docked_left_width, 0.0);
        assert_eq!(ultra.page_bounds.x, 0.0);

        let fs_hidden = compute_chrome_layout(ChromeLayoutInput {
            window_width: 1280.0,
            window_height: 800.0,
            rail_open: true,
            right_panel_open: true,
            fullscreen: true,
            fullscreen_bar_revealed: false,
        });
        assert!(!fs_hidden.top_bar_visible);
        assert_eq!(fs_hidden.top_bar_height, 0.0);
        assert_eq!(
            fs_hidden.page_bounds,
            PageBounds::new(0.0, 0.0, 1280.0, 800.0)
        );

        // Ctrl+L in fullscreen cleanly reveals the 30 px top bar.
        let fs_revealed = compute_chrome_layout(ChromeLayoutInput {
            fullscreen_bar_revealed: true,
            ..ChromeLayoutInput {
                window_width: 1280.0,
                window_height: 800.0,
                rail_open: true,
                right_panel_open: true,
                fullscreen: true,
                fullscreen_bar_revealed: false,
            }
        });
        assert!(fs_revealed.top_bar_visible);
        assert_eq!(fs_revealed.top_bar_height, 30.0);
        assert_eq!(fs_revealed.page_bounds.y, 30.0);
    }
}

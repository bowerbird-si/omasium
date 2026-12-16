//! Page-relative logical geometry and CEF popup placement/clipping.
pub use crate::{PageBounds, PageLayout as PageGeometry};
use serde::{Deserialize, Serialize};

/// Integer logical rectangle in view coordinates (matches CEF `Rect`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl LogicalRect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn is_empty(self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    pub const fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    pub const fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    pub fn contains(self, x: f32, y: f32) -> bool {
        !self.is_empty()
            && x >= self.x as f32
            && y >= self.y as f32
            && x < self.right() as f32
            && y < self.bottom() as f32
    }

    pub fn intersect(self, other: Self) -> Self {
        if self.is_empty() || other.is_empty() {
            return Self::default();
        }
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 <= x0 || y1 <= y0 {
            Self::default()
        } else {
            Self::new(x0, y0, x1 - x0, y1 - y0)
        }
    }
}

impl PageGeometry {
    pub fn view_rect(&self) -> LogicalRect {
        LogicalRect::new(0, 0, self.logical_width, self.logical_height)
    }

    pub fn contains_window_point(&self, x: f32, y: f32) -> bool {
        self.hit_test(x, y).is_some()
    }

    pub fn to_page(&self, x: f32, y: f32) -> (f32, f32) {
        (x - self.snapped.x, y - self.snapped.y)
    }

    /// Place a CEF popup widget inside the web page area. If CEF's requested
    /// rect overflows the page bounds, shift it to fit and record the offset so
    /// pointer input maps back to CEF's view coordinates. Always clip to the
    /// web area.
    pub fn place_popup(&self, cef_rect: LogicalRect) -> Option<PopupPlacement> {
        if cef_rect.is_empty() || self.snapped.is_empty() {
            return None;
        }
        let view = self.view_rect();
        let drawn_x = if cef_rect.right() > view.width {
            (view.width - cef_rect.width).max(0)
        } else if cef_rect.x < 0 {
            0
        } else {
            cef_rect.x
        };
        let drawn_y = if cef_rect.bottom() > view.height {
            (view.height - cef_rect.height).max(0)
        } else if cef_rect.y < 0 {
            0
        } else {
            cef_rect.y
        };
        let drawn_rect = LogicalRect::new(drawn_x, drawn_y, cef_rect.width, cef_rect.height);
        let clip_rect = drawn_rect.intersect(view);
        if clip_rect.is_empty() {
            return None;
        }
        Some(PopupPlacement {
            cef_rect,
            drawn_rect,
            clip_rect,
            shift_x: drawn_x - cef_rect.x,
            shift_y: drawn_y - cef_rect.y,
        })
    }
}

/// Resolved placement of a CEF popup widget in page-relative coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PopupPlacement {
    /// Original rect reported by CEF `OnPopupSize` in logical view coordinates.
    pub cef_rect: LogicalRect,
    /// Visual rect after shifting to fit inside the web area.
    pub drawn_rect: LogicalRect,
    /// Visible portion of `drawn_rect` clipped strictly to the web area.
    pub clip_rect: LogicalRect,
    /// Horizontal visual shift (`drawn_rect.x - cef_rect.x`).
    pub shift_x: i32,
    /// Vertical visual shift (`drawn_rect.y - cef_rect.y`).
    pub shift_y: i32,
}

impl PopupPlacement {
    pub fn contains_page_point(self, page_x: f32, page_y: f32) -> bool {
        self.clip_rect.contains(page_x, page_y)
    }

    /// Translate a page-relative point inside the shifted popup back to the
    /// logical view coordinate CEF expects.
    pub fn page_to_cef(self, page_x: f32, page_y: f32) -> (f32, f32) {
        (page_x - self.shift_x as f32, page_y - self.shift_y as f32)
    }

    pub fn window_drawn_bounds(self, page: PageBounds) -> PageBounds {
        PageBounds::new(
            page.x + self.drawn_rect.x as f32,
            page.y + self.drawn_rect.y as f32,
            self.drawn_rect.width as f32,
            self.drawn_rect.height as f32,
        )
    }

    pub fn window_clip_bounds(self, page: PageBounds) -> PageBounds {
        PageBounds::new(
            page.x + self.clip_rect.x as f32,
            page.y + self.clip_rect.y as f32,
            self.clip_rect.width as f32,
            self.clip_rect.height as f32,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_bounds_subtracts_measured_origin_once() {
        let geom = PageGeometry::new(1, PageBounds::new(200.0, 42.0, 760.0, 598.0), 2.0);
        assert!(!geom.contains_window_point(199.5, 100.0));
        assert!(!geom.contains_window_point(250.0, 41.5));
        assert!(geom.contains_window_point(200.0, 42.0));
        assert_eq!(geom.to_page(250.25, 142.5), (50.25, 100.5));
        assert_eq!(geom.view_rect(), LogicalRect::new(0, 0, 760, 598));
    }

    #[test]
    fn folding_rail_updates_viewport_once() {
        let start = PageGeometry::from_view(1, 960, 598, 1.0);
        let bounds = PageBounds::new(200.0, 42.0, 760.0, 598.0);
        let folded = start.next(bounds, 1.0).unwrap();
        assert_eq!(folded.revision, 2);
        assert!(folded.next(bounds, 1.0).is_none());
    }

    #[test]
    fn bottom_edge_popup_shifts_to_fit_and_inverts_input_offset() {
        let geom = PageGeometry::new(1, PageBounds::new(200.0, 42.0, 600.0, 400.0), 1.0);
        let cef_rect = LogicalRect::new(500, 360, 140, 120);
        let placed = geom.place_popup(cef_rect).unwrap();
        assert_eq!(placed.drawn_rect, LogicalRect::new(460, 280, 140, 120));
        assert_eq!(placed.clip_rect, LogicalRect::new(460, 280, 140, 120));
        assert_eq!((placed.shift_x, placed.shift_y), (-40, -80));
        // Clicking 10px inside the top-left of the shifted popup maps to 10px inside CEF's rect.
        assert!(placed.contains_page_point(470.0, 290.0));
        assert_eq!(placed.page_to_cef(470.0, 290.0), (510.0, 370.0));
        // Window bounds preserve the measured page origin.
        assert_eq!(
            placed.window_drawn_bounds(geom.snapped),
            PageBounds::new(660.0, 322.0, 140.0, 120.0)
        );
    }

    #[test]
    fn oversized_popup_clips_to_web_area() {
        let geom = PageGeometry::new(1, PageBounds::new(0.0, 42.0, 300.0, 200.0), 1.0);
        let cef_rect = LogicalRect::new(-20, 150, 400, 260);
        let placed = geom.place_popup(cef_rect).unwrap();
        assert_eq!(placed.drawn_rect, LogicalRect::new(0, 0, 400, 260));
        assert_eq!(placed.clip_rect, LogicalRect::new(0, 0, 300, 200));
        assert!(!placed.contains_page_point(305.0, 50.0));
        assert!(!placed.contains_page_point(50.0, 205.0));
    }
}

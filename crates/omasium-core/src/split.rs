//! Bounded 2-pane in-window split model (`docs/windows.md`).
//!
//! Hard design cap: in-window splits are strictly 2 panes maximum (horizontal
//! side-by-side or vertical stacked) with ratio clamped to `0.25..=0.75`.

use crate::id::{SplitPairId, TabId, WindowId};
use serde::{Deserialize, Serialize};

/// Minimum allowed split ratio (`25%`).
pub const MIN_SPLIT_RATIO: f32 = 0.25;

/// Maximum allowed split ratio (`75%`).
pub const MAX_SPLIT_RATIO: f32 = 0.75;

/// Default balanced split ratio (`50% / 50%`).
pub const DEFAULT_SPLIT_RATIO: f32 = 0.5;

/// Clamp a requested split ratio into `0.25..=0.75`, replacing non-finite
/// values (`NaN`, `±inf`) with [`DEFAULT_SPLIT_RATIO`].
#[must_use]
pub fn clamp_split_ratio(ratio: f32) -> f32 {
    if !ratio.is_finite() {
        return DEFAULT_SPLIT_RATIO;
    }
    ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
}

/// Split orientation inside a single window content slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitAxis {
    /// Side-by-side panes.
    #[default]
    Horizontal,
    /// Stacked top/bottom panes.
    Vertical,
}

impl SplitAxis {
    /// Toggle between horizontal and vertical orientation.
    #[must_use]
    pub const fn flipped(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

/// Which pane in a 2-pane split currently owns keyboard focus (`T0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitPane {
    #[default]
    Primary,
    Secondary,
}

impl SplitPane {
    /// Return the sibling pane.
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::Primary => Self::Secondary,
            Self::Secondary => Self::Primary,
        }
    }
}

/// Displayed content slot inside a single browser window (`docs/windows.md` §4).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum ContentSlot {
    Single(TabId),
    Split {
        pair_id: SplitPairId,
        axis: SplitAxis,
        ratio: f32,
        primary: TabId,
        secondary: TabId,
        focused: SplitPane,
    },
}

impl ContentSlot {
    /// Construct a [`ContentSlot::Split`] with its ratio strictly clamped to `0.25..=0.75`.
    #[must_use]
    pub fn split(
        pair_id: SplitPairId,
        axis: SplitAxis,
        ratio: f32,
        primary: TabId,
        secondary: TabId,
        focused: SplitPane,
    ) -> Self {
        Self::Split {
            pair_id,
            axis,
            ratio: clamp_split_ratio(ratio),
            primary,
            secondary,
            focused,
        }
    }

    /// Return the currently focused [`TabId`] (`T0` when window is focused).
    #[must_use]
    pub const fn focused_tab(&self) -> TabId {
        match *self {
            Self::Single(tab_id) => tab_id,
            Self::Split {
                primary,
                secondary,
                focused,
                ..
            } => match focused {
                SplitPane::Primary => primary,
                SplitPane::Secondary => secondary,
            },
        }
    }

    /// Return the visible-unfocused sibling [`TabId`] (`T1`), if currently split.
    #[must_use]
    pub const fn unfocused_tab(&self) -> Option<TabId> {
        match *self {
            Self::Single(_) => None,
            Self::Split {
                primary,
                secondary,
                focused,
                ..
            } => Some(match focused {
                SplitPane::Primary => secondary,
                SplitPane::Secondary => primary,
            }),
        }
    }

    /// Whether `tab_id` is currently displayed in this slot.
    #[must_use]
    pub fn contains(&self, tab_id: TabId) -> bool {
        match *self {
            Self::Single(id) => id == tab_id,
            Self::Split {
                primary, secondary, ..
            } => primary == tab_id || secondary == tab_id,
        }
    }

    /// Return the [`SplitPairId`] if this slot currently displays a split.
    #[must_use]
    pub const fn pair_id(&self) -> Option<SplitPairId> {
        match *self {
            Self::Single(_) => None,
            Self::Split { pair_id, .. } => Some(pair_id),
        }
    }

    /// Return all visible tabs in presentation order (`[tab]` or `[primary, secondary]`).
    #[must_use]
    pub fn visible_tabs(&self) -> Vec<TabId> {
        match *self {
            Self::Single(id) => vec![id],
            Self::Split {
                primary, secondary, ..
            } => vec![primary, secondary],
        }
    }
}

/// Persistent split pair record retained even when the user switches to another
/// tab in the same window so returning to either pane restores the pair atomically
/// with its stable [`SplitPairId`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SplitPair {
    pub pair_id: SplitPairId,
    pub window_id: WindowId,
    pub axis: SplitAxis,
    pub ratio: f32,
    pub primary: TabId,
    pub secondary: TabId,
    pub last_focused: SplitPane,
    pub pinned: bool,
}

impl SplitPair {
    /// Materialize this pair into a [`ContentSlot::Split`].
    #[must_use]
    pub fn to_content_slot(&self, focused: SplitPane) -> ContentSlot {
        ContentSlot::split(
            self.pair_id,
            self.axis,
            self.ratio,
            self.primary,
            self.secondary,
            focused,
        )
    }

    /// Return the pane position of `tab_id`, if it belongs to this pair.
    #[must_use]
    pub fn pane_of(&self, tab_id: TabId) -> Option<SplitPane> {
        if self.primary == tab_id {
            Some(SplitPane::Primary)
        } else if self.secondary == tab_id {
            Some(SplitPane::Secondary)
        } else {
            None
        }
    }

    /// Return the sibling of `tab_id`, if it belongs to this pair.
    #[must_use]
    pub fn sibling_of(&self, tab_id: TabId) -> Option<TabId> {
        if self.primary == tab_id {
            Some(self.secondary)
        } else if self.secondary == tab_id {
            Some(self.primary)
        } else {
            None
        }
    }
}

/// Options for creating a bounded 2-pane split via [`crate::BrowserState::split_tabs`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SplitOptions {
    pub axis: SplitAxis,
    pub ratio: f32,
    pub focused: SplitPane,
}

impl Default for SplitOptions {
    fn default() -> Self {
        Self {
            axis: SplitAxis::Horizontal,
            ratio: DEFAULT_SPLIT_RATIO,
            focused: SplitPane::Secondary,
        }
    }
}

/// How to re-attach a tab from another window into a target window (`tab.attach`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum AttachMode {
    /// Merge as an ordinary tab in the target window and activate it.
    AsTab,
    /// Merge directly into a 2-pane split alongside the target window's active tab.
    AsSplit { axis: SplitAxis, ratio: f32 },
}

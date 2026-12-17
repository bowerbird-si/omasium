//! Browser window model, MRU `Ctrl+Tab` frozen cycle state, and predictable
//! top-level rail entries.

use crate::id::{FolderId, PinId, ProfileId, SplitPairId, TabId, WindowId, WorkspaceId};
use crate::split::ContentSlot;
use serde::{Deserialize, Serialize};

/// Classification of a browser window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowKind {
    /// Ordinary human browsing window (`Main` or attached to a named workspace).
    #[default]
    Normal,
    /// Ephemeral private window with its own private profile context.
    Private,
    /// Window created via `Detach tab` or `Open beside` (`Ctrl+Shift+O`).
    Detached { source_window: Option<WindowId> },
}

/// Frozen `Ctrl+Tab` MRU switcher state (`docs/implementation.md` Phase 5.3).
///
/// While held, `frozen_order` does not reorder until the user releases/commits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MruCycleState {
    pub frozen_order: Vec<TabId>,
    pub cursor: usize,
    pub original_tab: Option<TabId>,
}

/// Top-level vertical rail entry used for predictable `Ctrl+1..9` shortcut
/// indexing (`docs/organization.md` §2 & `docs/windows.md` §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RailEntry {
    /// Top-level persistent pin.
    Pin(PinId),
    /// Top-level Pinned Folder (collapsed folders occupy 1 slot; children never shift numbering).
    Folder {
        folder_id: FolderId,
        collapsed: bool,
        contains_active: bool,
        item_count: usize,
    },
    /// Bounded 2-pane split pair occupying a single paired rail slot.
    SplitPair(SplitPairId),
    /// Ordinary ephemeral open tab.
    Tab(TabId),
}

/// A single desktop browser window holding ordered tabs, MRU focus order, and a
/// [`ContentSlot`] (`Single` or bounded 2-pane `Split`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub id: WindowId,
    pub kind: WindowKind,
    pub workspace_id: Option<WorkspaceId>,
    /// Ephemeral profile bound to a [`WindowKind::Private`] window.
    pub private_profile_id: Option<ProfileId>,
    /// Detached windows start with their vertical rail folded by default.
    pub rail_folded: bool,
    /// Ordered ephemeral/open tabs owned by this window.
    pub tabs: Vec<TabId>,
    /// Recent focus order (index 0 = most recently focused tab).
    pub mru_tabs: Vec<TabId>,
    /// Frozen `Ctrl+Tab` MRU cycle while the switcher chord is held.
    pub mru_cycle: Option<MruCycleState>,
    /// Currently presented content slot (`Single` or 2-pane `Split`).
    pub slot: Option<ContentSlot>,
}

impl Window {
    /// Whether this is a private window.
    #[must_use]
    pub const fn is_private(&self) -> bool {
        matches!(self.kind, WindowKind::Private)
    }

    /// Return the currently focused [`TabId`] in this window, if any.
    #[must_use]
    pub fn focused_tab(&self) -> Option<TabId> {
        self.slot.as_ref().map(ContentSlot::focused_tab)
    }

    /// Return the visible index of `tab_id` in this window's ordered tab list.
    #[must_use]
    pub fn tab_index(&self, tab_id: TabId) -> Option<usize> {
        self.tabs.iter().position(|&id| id == tab_id)
    }

    /// Promote `tab_id` to the head of `mru_tabs`.
    pub(crate) fn record_mru(&mut self, tab_id: TabId) {
        self.mru_tabs.retain(|&id| id != tab_id);
        self.mru_tabs.insert(0, tab_id);
    }

    /// Remove `tab_id` from `tabs`, `mru_tabs`, and any active `mru_cycle`.
    pub(crate) fn remove_tab_membership(&mut self, tab_id: TabId) {
        self.tabs.retain(|&id| id != tab_id);
        self.mru_tabs.retain(|&id| id != tab_id);
        if let Some(cycle) = &mut self.mru_cycle {
            cycle.frozen_order.retain(|&id| id != tab_id);
            if cycle.frozen_order.is_empty() {
                self.mru_cycle = None;
            } else if cycle.cursor >= cycle.frozen_order.len() {
                cycle.cursor = cycle.frozen_order.len() - 1;
            }
        }
    }
}

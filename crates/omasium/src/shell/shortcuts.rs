//! Direct keyboard shortcut classification, 180 ms held-`Ctrl` in-place hint
//! state machine, explicit 8-tier Escape stack, and `F6` / `Shift+F6` focus
//! region cycling (`BWB-1515`, `docs/plan.md`, `docs/right-panel.md` §5 & §6).

use std::time::{Duration, Instant};

use omasium_protocol::ActionCatalog;

use super::layout::PanelPresentation;

/// Delay before holding bare `Ctrl` reveals `1..9` tab index badges in place.
pub const HELD_CTRL_HINT_DELAY: Duration = Duration::from_millis(180);

/// Pure state transition emitted when modifier keys change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldCtrlTransition {
    /// No timer or visibility change needed.
    NoChange,
    /// Schedule a 180 ms timer tagged with `generation`.
    StartTimer(u64),
    /// Cancel any pending timer and immediately hide visible badges.
    Hide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HintPhase {
    Idle,
    Pending {
        started_at: Instant,
        generation: u64,
    },
    Visible {
        generation: u64,
    },
}

/// Deterministic state machine for held-`Ctrl` (180 ms) in-place `1..9` tab hints.
///
/// Invariants:
/// - Holding pure `Ctrl` (no Shift/Alt/Super) starts a 180 ms timer.
/// - Releasing `Ctrl` or adding another modifier cancels the timer and hides hints immediately.
/// - Pressing any chord/key while pending cancels the timer so quick chords act immediately
///   without flashing badges.
/// - Stale timers from earlier generations are ignored.
#[derive(Clone, Debug)]
pub struct HeldCtrlHints {
    phase: HintPhase,
    next_generation: u64,
}

impl Default for HeldCtrlHints {
    fn default() -> Self {
        Self::new()
    }
}

impl HeldCtrlHints {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            phase: HintPhase::Idle,
            next_generation: 1,
        }
    }

    /// True when the rail should render `1..9` index badges in place of tab icons.
    #[must_use]
    pub const fn is_visible(&self) -> bool {
        matches!(self.phase, HintPhase::Visible { .. })
    }

    /// Update state on a modifier-key change event.
    pub fn on_modifiers_changed(
        &mut self,
        control: bool,
        shift: bool,
        alt: bool,
        platform: bool,
        now: Instant,
    ) -> HeldCtrlTransition {
        let pure_ctrl = control && !shift && !alt && !platform;
        if pure_ctrl {
            match self.phase {
                HintPhase::Idle => {
                    let generation = self.next_generation;
                    self.next_generation = self.next_generation.saturating_add(1).max(1);
                    self.phase = HintPhase::Pending {
                        started_at: now,
                        generation,
                    };
                    HeldCtrlTransition::StartTimer(generation)
                }
                HintPhase::Pending { .. } | HintPhase::Visible { .. } => {
                    HeldCtrlTransition::NoChange
                }
            }
        } else if self.phase != HintPhase::Idle {
            self.phase = HintPhase::Idle;
            HeldCtrlTransition::Hide
        } else {
            HeldCtrlTransition::NoChange
        }
    }

    /// Invoked when the 180 ms timer for `generation` fires.
    /// Returns `true` iff hints transitioned from hidden to visible.
    pub fn on_timer_fired(&mut self, generation: u64, now: Instant) -> bool {
        match self.phase {
            HintPhase::Pending {
                started_at,
                generation: pending_gen,
            } if pending_gen == generation
                && now.saturating_duration_since(started_at) >= HELD_CTRL_HINT_DELAY =>
            {
                self.phase = HintPhase::Visible { generation };
                true
            }
            _ => false,
        }
    }

    /// Invoked when a quick keyboard shortcut fires or the window loses focus.
    /// Returns `true` if visible hints were hidden.
    pub fn cancel_or_hide(&mut self) -> bool {
        let was_visible = self.is_visible();
        self.phase = HintPhase::Idle;
        was_visible
    }
}

/// Top-level keyboard focus regions cycled cleanly by `F6` / `Shift+F6`
/// (`docs/right-panel.md` §6, `BWB-1515`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FocusRegion {
    LeftRail,
    #[default]
    Page,
    RightPanel,
}

/// Cycle focus forward (`F6`) or backward (`Shift+F6`) across currently reachable
/// window regions (`LeftRail` ↔ `Page` ↔ `RightPanel`).
///
/// When the right panel is maximized (`Ctrl+Alt+E`), the page is covered so cycling
/// moves cleanly between `LeftRail` (if open) and `RightPanel`.
#[must_use]
pub fn cycle_focus_region(
    current: FocusRegion,
    reverse: bool,
    rail_visible: bool,
    right_panel_presentation: PanelPresentation,
) -> FocusRegion {
    let mut regions = Vec::with_capacity(3);
    if rail_visible {
        regions.push(FocusRegion::LeftRail);
    }
    if right_panel_presentation != PanelPresentation::Maximized {
        regions.push(FocusRegion::Page);
    }
    if right_panel_presentation.is_open() {
        regions.push(FocusRegion::RightPanel);
    }
    if regions.is_empty() {
        return FocusRegion::Page;
    }
    let idx = regions.iter().position(|&r| r == current);
    match idx {
        Some(pos) => {
            let len = regions.len();
            let next = if reverse {
                (pos + len - 1) % len
            } else {
                (pos + 1) % len
            };
            regions[next]
        }
        None => {
            if reverse {
                *regions.last().expect("non-empty")
            } else {
                regions[0]
            }
        }
    }
}

/// Canonical 8-tier Escape stack priority (`docs/right-panel.md` §5, `BWB-1515`).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EscapeTier {
    /// Tier 1: Text-input internals (IME composition, inline address edit / selection).
    TextInputInternals = 1,
    /// Tier 2: Trusted decision sheet (grant, hand-off, private-write consent, page details dialog).
    DecisionSheet = 2,
    /// Tier 3: Palette (`Ctrl+K`), workspace dropdown (`Ctrl+Shift+J`), `Ctrl+Tab` switcher, Archive.
    PaletteOrSwitcher = 3,
    /// Tier 4: Link preview (Peek).
    Peek = 4,
    /// Tier 5: Tab Overview (`Ctrl+Shift+A`).
    TabOverview = 5,
    /// Tier 6: Left rail overlay (at `<= 600 px`).
    LeftRailOverlay = 6,
    /// Tier 7: Right panel when Maximized (restores to drawer) or when Overlay (closes).
    RightPanelMaximizedOrOverlay = 7,
    /// Tier 8: Docked right panel returns focus to page without closing; page receives Escape directly.
    DockedPanelOrPage = 8,
}

/// Concrete Escape action resolved from the 8-tier Escape stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EscapeAction {
    /// Tier 1: Cancel active IME composition (page or chrome editor).
    CancelImeComposition,
    /// Tier 1: Cancel inline address-bar editing and return focus.
    CancelAddressEdit,
    /// Tier 2: Dismiss trusted decision sheet / modal dialog (pending request stays reachable).
    DismissDecisionSheet,
    /// Tier 3: Cancel frozen `Ctrl+Tab` MRU switcher without changing tab.
    CancelMruSwitcher,
    /// Tier 3: Dismiss workspace switcher dropdown (`Ctrl+Shift+J`).
    DismissWorkspaceDropdown,
    /// Tier 3: Dismiss `Ctrl+K` / `Ctrl+Shift+P` palette.
    DismissPalette,
    /// Tier 3: Dismiss unified Archive overlay (`Ctrl+H` / `Ctrl+J`).
    DismissArchive,
    /// Tier 4: Dismiss Peek link preview.
    DismissPeek,
    /// Tier 5: Dismiss Tab Overview grid (`Ctrl+Shift+A`).
    DismissTabOverview,
    /// Tier 6: Close left-rail overlay on ultra-narrow (`<= 600 px`) tiles.
    CloseLeftRailOverlay,
    /// Tier 7: Restore a maximized right panel back to drawer width (does NOT close).
    RestoreMaximizedRightPanel,
    /// Tier 7: Close an overlaid right panel cleanly.
    CloseOverlayRightPanel,
    /// Tier 8: Return keyboard focus from a Docked right panel to the page, leaving panel OPEN.
    ReturnFocusFromDockedPanelToPage,
    /// Tier 8: Leave fullscreen when no higher surface is active and focus isn't inside a site needing Esc.
    ExitFullscreen,
    /// Tier 8: Forward Escape directly to the web page (never closes docked panels).
    ForwardToPage,
}

impl EscapeAction {
    /// Return the canonical [`EscapeTier`] (`1..=8`) to which this action belongs.
    #[allow(dead_code)]
    #[must_use]
    pub const fn tier(self) -> EscapeTier {
        match self {
            Self::CancelImeComposition | Self::CancelAddressEdit => EscapeTier::TextInputInternals,
            Self::DismissDecisionSheet => EscapeTier::DecisionSheet,
            Self::CancelMruSwitcher
            | Self::DismissWorkspaceDropdown
            | Self::DismissPalette
            | Self::DismissArchive => EscapeTier::PaletteOrSwitcher,
            Self::DismissPeek => EscapeTier::Peek,
            Self::DismissTabOverview => EscapeTier::TabOverview,
            Self::CloseLeftRailOverlay => EscapeTier::LeftRailOverlay,
            Self::RestoreMaximizedRightPanel | Self::CloseOverlayRightPanel => {
                EscapeTier::RightPanelMaximizedOrOverlay
            }
            Self::ReturnFocusFromDockedPanelToPage | Self::ExitFullscreen | Self::ForwardToPage => {
                EscapeTier::DockedPanelOrPage
            }
        }
    }
}

/// Snapshot of active browser surfaces inspected by [`resolve_escape_action`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EscapeContext {
    pub ime_composing: bool,
    pub address_editing: bool,
    pub decision_sheet_open: bool,
    pub mru_switcher_open: bool,
    pub workspace_dropdown_open: bool,
    pub palette_open: bool,
    pub archive_open: bool,
    pub peek_open: bool,
    pub tab_overview_open: bool,
    pub rail_presentation: PanelPresentation,
    pub right_panel_presentation: PanelPresentation,
    pub focus_region: FocusRegion,
    pub fullscreen: bool,
}

/// Deterministically resolve the single top-most [`EscapeAction`] following the
/// explicit 8-tier Escape stack in `docs/right-panel.md` §5 (`BWB-1515`).
///
/// Key invariants:
/// - IME composition ALWAYS wins first (Tier 1).
/// - Pressing `Esc` in `Ctrl+K` palette (when not IME composing) dismisses the palette
///   in one press (Tier 3) and restores prior focus.
/// - Pressing `Esc` with a Maximized right panel restores it to drawer width without closing (Tier 7).
/// - Pressing `Esc` inside a Docked right panel returns focus to the page and LEAVES THE PANEL OPEN (Tier 8).
/// - Pressing `Esc` inside the page when a Docked right panel is open forwards directly to the page (Tier 8).
#[must_use]
pub fn resolve_escape_action(ctx: EscapeContext) -> EscapeAction {
    // Tier 1: Text-input internals (IME composition first; inline address edit when no modal covers it).
    if ctx.ime_composing {
        return EscapeAction::CancelImeComposition;
    }
    if ctx.address_editing
        && !ctx.decision_sheet_open
        && !ctx.mru_switcher_open
        && !ctx.workspace_dropdown_open
        && !ctx.palette_open
        && !ctx.archive_open
    {
        return EscapeAction::CancelAddressEdit;
    }

    // Tier 2: Trusted decision sheet (grant, hand-off, private consent, Page details dialog).
    if ctx.decision_sheet_open {
        return EscapeAction::DismissDecisionSheet;
    }

    // Tier 3: Palette (`Ctrl+K`), workspace dropdown (`Ctrl+Shift+J`), `Ctrl+Tab` switcher, Archive.
    if ctx.mru_switcher_open {
        return EscapeAction::CancelMruSwitcher;
    }
    if ctx.workspace_dropdown_open {
        return EscapeAction::DismissWorkspaceDropdown;
    }
    if ctx.palette_open {
        return EscapeAction::DismissPalette;
    }
    if ctx.archive_open {
        return EscapeAction::DismissArchive;
    }

    // Tier 4: Link preview (Peek).
    if ctx.peek_open {
        return EscapeAction::DismissPeek;
    }

    // Tier 5: Tab Overview (`Ctrl+Shift+A`).
    if ctx.tab_overview_open {
        return EscapeAction::DismissTabOverview;
    }

    // Tier 6: Left rail overlay (at `<= 600 px`).
    if ctx.rail_presentation == PanelPresentation::Overlay {
        return EscapeAction::CloseLeftRailOverlay;
    }

    // Tier 7: Right panel when Maximized (restores to drawer) or Overlay (closes cleanly).
    if ctx.right_panel_presentation == PanelPresentation::Maximized {
        return EscapeAction::RestoreMaximizedRightPanel;
    }
    if ctx.right_panel_presentation == PanelPresentation::Overlay {
        return EscapeAction::CloseOverlayRightPanel;
    }

    // Tier 8: Docked right panel returns keyboard focus to page WITHOUT closing;
    // pressing Esc in the page goes directly to the site.
    if ctx.right_panel_presentation == PanelPresentation::Docked
        && ctx.focus_region == FocusRegion::RightPanel
    {
        return EscapeAction::ReturnFocusFromDockedPanelToPage;
    }
    if ctx.fullscreen {
        return EscapeAction::ExitFullscreen;
    }
    EscapeAction::ForwardToPage
}

/// True when the given keystroke belongs to the trusted browser shell and must
/// not leak stray key-down or key-up transitions into the embedded web view.
///
/// Explicitly leaves `Ctrl+Space` unreserved so Wayland IME (e.g. Mozc) and
/// sites always receive it cleanly.
#[must_use]
pub fn is_shell_shortcut(key: &str, control: bool, shift: bool, alt: bool, platform: bool) -> bool {
    let key = key.to_ascii_lowercase();
    if control && !alt && !platform {
        return if shift {
            matches!(
                key.as_str(),
                "b" | "t"
                    | "a"
                    | "d"
                    | "i"
                    | "p"
                    | "l"
                    | "m"
                    | "n"
                    | "c"
                    | "j"
                    | "."
                    | ">"
                    | "\\"
                    | "|"
                    | "+"
                    | "/"
                    | "?"
                    | "tab"
                    | "pageup"
                    | "pagedown"
            )
        } else {
            matches!(
                key.as_str(),
                "l" | "t"
                    | "w"
                    | "q"
                    | "r"
                    | "k"
                    | "h"
                    | "j"
                    | "d"
                    | "b"
                    | "f"
                    | "u"
                    | "p"
                    | "?"
                    | "1"
                    | "2"
                    | "3"
                    | "4"
                    | "5"
                    | "6"
                    | "7"
                    | "8"
                    | "9"
                    | "pageup"
                    | "pagedown"
                    | "tab"
                    | "="
                    | "+"
                    | "-"
                    | "0"
            )
        };
    }
    if control && alt && !shift && !platform {
        return matches!(key.as_str(), "b" | "e" | "n" | "a" | "r" | "m" | "d");
    }
    if alt && shift && !control && !platform {
        return matches!(key.as_str(), "m");
    }
    if alt && !control && !shift && !platform {
        return matches!(
            key.as_str(),
            "left" | "right" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"
        );
    }
    if shift && !control && !alt && !platform {
        return matches!(key.as_str(), "f3" | "f6");
    }
    if !control && !alt && !shift && !platform {
        return matches!(key.as_str(), "f3" | "f5" | "f6" | "f11" | "f12");
    }
    false
}

/// Look up the canonical `omasium-protocol` action summary for a shell action ID.
#[must_use]
pub fn catalog_action_summary(id: &str) -> Option<&'static str> {
    ActionCatalog::standard()
        .describe(id)
        .map(|spec| spec.summary.as_str())
}

/// Look up the canonical `omasium-protocol` action ID string corresponding to a
/// shell action, verifying it exists in the shared `ActionCatalog`.
#[cfg(test)]
#[must_use]
pub fn verified_catalog_action_id(id: &'static str) -> Option<&'static str> {
    ActionCatalog::standard().describe(id).map(|_| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_ctrl_hints_reveal_after_180ms_and_cancel_on_quick_chord_or_release() {
        let mut hints = HeldCtrlHints::new();
        let t0 = Instant::now();
        assert!(!hints.is_visible());

        assert_eq!(
            hints.on_modifiers_changed(true, false, false, false, t0),
            HeldCtrlTransition::StartTimer(1)
        );
        assert!(!hints.is_visible());

        assert!(!hints.on_timer_fired(1, t0 + Duration::from_millis(120)));
        assert!(!hints.is_visible());

        assert!(hints.on_timer_fired(1, t0 + Duration::from_millis(180)));
        assert!(hints.is_visible());

        assert_eq!(
            hints.on_modifiers_changed(false, false, false, false, t0 + Duration::from_millis(250)),
            HeldCtrlTransition::Hide
        );
        assert!(!hints.is_visible());

        assert_eq!(
            hints.on_modifiers_changed(true, false, false, false, t0 + Duration::from_millis(300)),
            HeldCtrlTransition::StartTimer(2)
        );
        assert!(!hints.cancel_or_hide());
        assert!(!hints.on_timer_fired(2, t0 + Duration::from_millis(600)));
        assert!(!hints.is_visible());

        assert_eq!(
            hints.on_modifiers_changed(true, false, false, false, t0 + Duration::from_millis(700)),
            HeldCtrlTransition::StartTimer(3)
        );
        assert_eq!(
            hints.on_modifiers_changed(true, true, false, false, t0 + Duration::from_millis(750)),
            HeldCtrlTransition::Hide
        );
        assert!(!hints.on_timer_fired(3, t0 + Duration::from_millis(1000)));
        assert!(!hints.is_visible());
    }

    #[test]
    fn escape_stack_strictly_obeys_all_eight_tiers_top_first() {
        // Every layer open at once -> unwind strictly from Tier 1 down to Tier 8!
        let mut ctx = EscapeContext {
            ime_composing: true,
            address_editing: false,
            decision_sheet_open: true,
            mru_switcher_open: true,
            workspace_dropdown_open: true,
            palette_open: true,
            archive_open: true,
            peek_open: true,
            tab_overview_open: true,
            rail_presentation: PanelPresentation::Overlay,
            right_panel_presentation: PanelPresentation::Maximized,
            focus_region: FocusRegion::RightPanel,
            fullscreen: false,
        };

        // Tier 1: IME composition always wins first.
        let a1 = resolve_escape_action(ctx);
        assert_eq!(a1, EscapeAction::CancelImeComposition);
        assert_eq!(a1.tier(), EscapeTier::TextInputInternals);
        ctx.ime_composing = false;

        // Tier 2: Trusted decision sheet / modal dialog.
        let a2 = resolve_escape_action(ctx);
        assert_eq!(a2, EscapeAction::DismissDecisionSheet);
        assert_eq!(a2.tier(), EscapeTier::DecisionSheet);
        ctx.decision_sheet_open = false;

        // Tier 3: Ctrl+Tab switcher -> Workspace dropdown -> Palette -> Archive.
        let a3a = resolve_escape_action(ctx);
        assert_eq!(a3a, EscapeAction::CancelMruSwitcher);
        assert_eq!(a3a.tier(), EscapeTier::PaletteOrSwitcher);
        ctx.mru_switcher_open = false;

        let a3b = resolve_escape_action(ctx);
        assert_eq!(a3b, EscapeAction::DismissWorkspaceDropdown);
        assert_eq!(a3b.tier(), EscapeTier::PaletteOrSwitcher);
        ctx.workspace_dropdown_open = false;

        let a3c = resolve_escape_action(ctx);
        assert_eq!(a3c, EscapeAction::DismissPalette);
        assert_eq!(a3c.tier(), EscapeTier::PaletteOrSwitcher);
        ctx.palette_open = false;

        let a3d = resolve_escape_action(ctx);
        assert_eq!(a3d, EscapeAction::DismissArchive);
        assert_eq!(a3d.tier(), EscapeTier::PaletteOrSwitcher);
        ctx.archive_open = false;

        // Tier 4: Link preview (Peek).
        let a4 = resolve_escape_action(ctx);
        assert_eq!(a4, EscapeAction::DismissPeek);
        assert_eq!(a4.tier(), EscapeTier::Peek);
        ctx.peek_open = false;

        // Tier 5: Tab Overview.
        let a5 = resolve_escape_action(ctx);
        assert_eq!(a5, EscapeAction::DismissTabOverview);
        assert_eq!(a5.tier(), EscapeTier::TabOverview);
        ctx.tab_overview_open = false;

        // Tier 6: Left rail overlay (<= 600 px).
        let a6 = resolve_escape_action(ctx);
        assert_eq!(a6, EscapeAction::CloseLeftRailOverlay);
        assert_eq!(a6.tier(), EscapeTier::LeftRailOverlay);
        ctx.rail_presentation = PanelPresentation::Docked;

        // Tier 7a: Maximized right panel restores to drawer (does NOT close!).
        let a7a = resolve_escape_action(ctx);
        assert_eq!(a7a, EscapeAction::RestoreMaximizedRightPanel);
        assert_eq!(a7a.tier(), EscapeTier::RightPanelMaximizedOrOverlay);

        // Tier 7b: Overlay right panel closes cleanly.
        ctx.right_panel_presentation = PanelPresentation::Overlay;
        let a7b = resolve_escape_action(ctx);
        assert_eq!(a7b, EscapeAction::CloseOverlayRightPanel);
        assert_eq!(a7b.tier(), EscapeTier::RightPanelMaximizedOrOverlay);

        // Tier 8a: Docked right panel with focus inside panel -> returns focus to page WITHOUT closing!
        ctx.right_panel_presentation = PanelPresentation::Docked;
        ctx.focus_region = FocusRegion::RightPanel;
        let a8a = resolve_escape_action(ctx);
        assert_eq!(a8a, EscapeAction::ReturnFocusFromDockedPanelToPage);
        assert_eq!(a8a.tier(), EscapeTier::DockedPanelOrPage);

        // Tier 8b: Docked right panel with focus in page -> forwards directly to site!
        ctx.focus_region = FocusRegion::Page;
        let a8b = resolve_escape_action(ctx);
        assert_eq!(a8b, EscapeAction::ForwardToPage);
        assert_eq!(a8b.tier(), EscapeTier::DockedPanelOrPage);
    }

    #[test]
    fn f6_and_shift_f6_cycle_focus_across_visible_regions() {
        // Rail + Page + Docked Right Panel -> full 3-region cycle.
        assert_eq!(
            cycle_focus_region(FocusRegion::Page, false, true, PanelPresentation::Docked),
            FocusRegion::RightPanel
        );
        assert_eq!(
            cycle_focus_region(
                FocusRegion::RightPanel,
                false,
                true,
                PanelPresentation::Docked
            ),
            FocusRegion::LeftRail
        );
        assert_eq!(
            cycle_focus_region(
                FocusRegion::LeftRail,
                false,
                true,
                PanelPresentation::Docked
            ),
            FocusRegion::Page
        );
        // Reverse (Shift+F6):
        assert_eq!(
            cycle_focus_region(FocusRegion::Page, true, true, PanelPresentation::Docked),
            FocusRegion::LeftRail
        );
        assert_eq!(
            cycle_focus_region(FocusRegion::LeftRail, true, true, PanelPresentation::Docked),
            FocusRegion::RightPanel
        );

        // Right panel closed -> toggles cleanly between LeftRail and Page.
        assert_eq!(
            cycle_focus_region(FocusRegion::Page, false, true, PanelPresentation::Closed),
            FocusRegion::LeftRail
        );

        // Right panel Maximized -> skips hidden Page, toggles between LeftRail and RightPanel.
        assert_eq!(
            cycle_focus_region(
                FocusRegion::RightPanel,
                false,
                true,
                PanelPresentation::Maximized
            ),
            FocusRegion::LeftRail
        );
        assert_eq!(
            cycle_focus_region(
                FocusRegion::LeftRail,
                false,
                true,
                PanelPresentation::Maximized
            ),
            FocusRegion::RightPanel
        );
    }

    #[test]
    fn shell_shortcuts_cover_phase_5_2a_chords_and_preserve_ctrl_space() {
        for (key, ctrl, shift, alt) in [
            ("t", true, false, false),
            ("t", true, true, false),
            ("w", true, false, false),
            ("b", true, true, false),
            ("b", true, false, true),
            ("e", true, false, true),
            ("n", true, false, true),
            ("a", true, false, true),
            ("r", true, false, true),
            ("m", true, false, true),
            ("d", true, false, true),
            (".", true, true, false),
            ("h", true, false, false),
            ("j", true, false, false),
            ("j", true, true, false),
            ("p", true, true, false),
            ("l", true, true, false),
            ("m", true, true, false),
            ("c", true, true, false),
            ("a", true, true, false),
            ("f6", false, false, false),
            ("f6", false, true, false),
            ("pageup", true, false, false),
            ("pagedown", true, false, false),
            ("m", false, true, true),
        ] {
            assert!(
                is_shell_shortcut(key, ctrl, shift, alt, false),
                "expected shell shortcut for key={key} ctrl={ctrl} shift={shift} alt={alt}"
            );
        }
        for digit in ["1", "2", "3", "4", "5", "6", "7", "8", "9"] {
            assert!(is_shell_shortcut(digit, true, false, false, false));
        }

        // Ctrl+Space MUST remain unreserved for Mozc / Wayland IME.
        assert!(!is_shell_shortcut("space", true, false, false, false));
        // Ordinary typing is never swallowed.
        assert!(!is_shell_shortcut("a", false, false, false, false));
        assert!(!is_shell_shortcut("a", false, true, false, false));
    }

    #[test]
    fn phase_5_2a_actions_exist_in_canonical_protocol_catalog() {
        for action_id in [
            "tab.open",
            "tab.close",
            "tab.activate",
            "tab.reload",
            "tab.navigate",
            "tab.back",
            "tab.forward",
            "panel.toggle",
            "panel.open",
            "panel.maximize",
            "panel.restore",
            "reader.toggle",
            "reader.view",
            "reader.mode",
            "page.copy_markdown",
            "reading_list.save",
            "reading_list.open",
            "bookmark.add",
            "note.open",
            "note.append",
            "archive.downloads",
            "workspace.switch",
        ] {
            assert_eq!(
                verified_catalog_action_id(action_id),
                Some(action_id),
                "expected canonical action '{action_id}' in ActionCatalog"
            );
        }
    }
}

//! Direct keyboard shortcut classification and the 180 ms held-`Ctrl`
//! in-place hint visibility state machine (`docs/plan.md`, `docs/right-panel.md` §6).

use std::time::{Duration, Instant};

use omasium_protocol::ActionCatalog;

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
                "b" | "t" | "a" | "d" | "i" | "." | ">" | "+" | "tab" | "pageup" | "pagedown"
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
                    | "d"
                    | "b"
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
        return matches!(key.as_str(), "b" | "e" | "n" | "a");
    }
    if alt && !control && !shift && !platform {
        return matches!(key.as_str(), "left" | "right");
    }
    if !control && !alt && !shift && !platform {
        return matches!(key.as_str(), "f5" | "f11");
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
/// Phase 5.1 shell action, verifying it exists in the shared `ActionCatalog`.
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

        // Press pure Ctrl -> starts generation 1 timer, not visible yet.
        assert_eq!(
            hints.on_modifiers_changed(true, false, false, false, t0),
            HeldCtrlTransition::StartTimer(1)
        );
        assert!(!hints.is_visible());

        // Firing before 180 ms does not reveal.
        assert!(!hints.on_timer_fired(1, t0 + Duration::from_millis(120)));
        assert!(!hints.is_visible());

        // Firing at 180 ms reveals hints in place.
        assert!(hints.on_timer_fired(1, t0 + Duration::from_millis(180)));
        assert!(hints.is_visible());

        // Releasing Ctrl immediately hides hints.
        assert_eq!(
            hints.on_modifiers_changed(false, false, false, false, t0 + Duration::from_millis(250)),
            HeldCtrlTransition::Hide
        );
        assert!(!hints.is_visible());

        // Quick chord before 180 ms cancels pending timer without flashing hints.
        assert_eq!(
            hints.on_modifiers_changed(true, false, false, false, t0 + Duration::from_millis(300)),
            HeldCtrlTransition::StartTimer(2)
        );
        assert!(!hints.cancel_or_hide());
        assert!(!hints.on_timer_fired(2, t0 + Duration::from_millis(600)));
        assert!(!hints.is_visible());

        // Adding Shift cancels pure-Ctrl hold.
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
    fn shell_shortcuts_cover_multitab_chords_and_preserve_ctrl_space() {
        assert!(is_shell_shortcut("t", true, false, false, false));
        assert!(is_shell_shortcut("t", true, true, false, false));
        assert!(is_shell_shortcut("w", true, false, false, false));
        assert!(is_shell_shortcut("b", true, true, false, false));
        assert!(is_shell_shortcut("b", true, false, true, false));
        assert!(is_shell_shortcut(".", true, true, false, false));
        assert!(is_shell_shortcut("h", true, false, false, false));
        assert!(is_shell_shortcut("a", true, true, false, false));
        assert!(is_shell_shortcut("pageup", true, false, false, false));
        assert!(is_shell_shortcut("pagedown", true, false, false, false));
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
    fn core_shell_actions_exist_in_canonical_protocol_catalog() {
        for action_id in [
            "tab.open",
            "tab.close",
            "tab.activate",
            "tab.reload",
            "tab.navigate",
            "tab.back",
            "tab.forward",
            "panel.toggle",
            "bookmark.add",
        ] {
            assert_eq!(
                verified_catalog_action_id(action_id),
                Some(action_id),
                "expected canonical action '{action_id}' in ActionCatalog"
            );
        }
    }
}

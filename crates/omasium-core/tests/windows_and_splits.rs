use omasium_core::{
    AttachMode, BrowserState, ContentSlot, CoreError, DEFAULT_SPLIT_RATIO, FakeClock,
    MAX_SPLIT_RATIO, MIN_SPLIT_RATIO, OpenTabOptions, RailEntry, SplitAxis, SplitOptions,
    SplitPane, TabLifecycleTier, WindowKind,
};
use omasium_engine::FakeEngine;
use std::sync::Arc;

fn setup() -> (Arc<FakeClock>, BrowserState, FakeEngine) {
    let clock = Arc::new(FakeClock::default());
    let state = BrowserState::with_clock(clock.clone());
    let engine = FakeEngine::new();
    (clock, state, engine)
}

#[test]
fn content_slot_split_clamping_swap_flip_focus_unsplit_and_close_collapse() {
    let (_clock, mut state, mut engine) = setup();
    let studio_id = state.create_profile("Studio").unwrap();
    let win = state.create_window(None).unwrap();

    let t1 = state
        .open_tab(
            win,
            "https://github.com/pr/482",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let t2 = state
        .open_tab(
            win,
            "https://staging.example.com/",
            OpenTabOptions {
                profile_override: Some(studio_id),
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let t3 = state
        .open_tab(
            win,
            "https://docs.rs/",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    // Cannot split a tab with itself.
    assert_eq!(
        state.split_tabs(win, t1, t1, SplitOptions::default(), &mut engine),
        Err(CoreError::CannotSplitSameTab(t1))
    );

    // Ratio clamping on split creation: 0.05 clamps to 0.25.
    let pair_id = state
        .split_tabs(
            win,
            t1,
            t2,
            SplitOptions {
                axis: SplitAxis::Horizontal,
                ratio: 0.05,
                focused: SplitPane::Secondary,
            },
            &mut engine,
        )
        .unwrap();
    assert_eq!(
        state.window(win).unwrap().slot,
        Some(ContentSlot::Split {
            pair_id,
            axis: SplitAxis::Horizontal,
            ratio: MIN_SPLIT_RATIO,
            primary: t1,
            secondary: t2,
            focused: SplitPane::Secondary,
        })
    );
    // Independent profiles preserved across split panes.
    assert_eq!(
        state.tab(t1).unwrap().profile_id,
        state.default_profile_id()
    );
    assert_eq!(state.tab(t2).unwrap().profile_id, studio_id);
    // Focused pane is T0, sibling pane is T1.
    assert_eq!(state.tab(t2).unwrap().tier(), TabLifecycleTier::T0Focused);
    assert_eq!(
        state.tab(t1).unwrap().tier(),
        TabLifecycleTier::T1VisibleUnfocused
    );
    // Split occupies 1 paired rail entry.
    let rail = state.visible_rail_entries(win).unwrap();
    assert_eq!(
        rail,
        vec![RailEntry::SplitPair(pair_id), RailEntry::Tab(t3)]
    );

    // Hard cap 2 panes: cannot split a tab already in a split pair.
    assert_eq!(
        state.split_tabs(win, t1, t3, SplitOptions::default(), &mut engine),
        Err(CoreError::AlreadyInSplit(t1))
    );

    // Ratio clamping: upper bound, NaN, Inf, double-click reset.
    assert_eq!(state.set_split_ratio(win, 0.99).unwrap(), MAX_SPLIT_RATIO);
    assert_eq!(
        state.set_split_ratio(win, f32::NAN).unwrap(),
        DEFAULT_SPLIT_RATIO
    );
    assert_eq!(
        state.set_split_ratio(win, f32::INFINITY).unwrap(),
        DEFAULT_SPLIT_RATIO
    );
    assert_eq!(state.set_split_ratio(win, 0.62).unwrap(), 0.62);
    assert_eq!(state.reset_split_ratio(win).unwrap(), DEFAULT_SPLIT_RATIO);

    // Swap panes flips primary/secondary while keeping focus on t2.
    state.swap_split_panes(win).unwrap();
    assert_eq!(
        state.window(win).unwrap().slot,
        Some(ContentSlot::Split {
            pair_id,
            axis: SplitAxis::Horizontal,
            ratio: DEFAULT_SPLIT_RATIO,
            primary: t2,
            secondary: t1,
            focused: SplitPane::Primary,
        })
    );
    assert_eq!(state.window(win).unwrap().focused_tab(), Some(t2));

    // Flip axis Horizontal <-> Vertical.
    assert_eq!(state.flip_split_axis(win).unwrap(), SplitAxis::Vertical);
    assert_eq!(state.flip_split_axis(win).unwrap(), SplitAxis::Horizontal);

    // Focus pane moves T0 <-> T1 cleanly.
    assert_eq!(
        state
            .focus_split_pane(win, SplitPane::Secondary, &mut engine)
            .unwrap(),
        t1
    );
    assert_eq!(state.tab(t1).unwrap().tier(), TabLifecycleTier::T0Focused);
    assert_eq!(
        state.tab(t2).unwrap().tier(),
        TabLifecycleTier::T1VisibleUnfocused
    );

    // Switching away to t3 hides BOTH split panes together; switching back restores
    // the exact same pair_id atomically!
    state.activate_tab(t3, &mut engine).unwrap();
    assert_eq!(
        state.window(win).unwrap().slot,
        Some(ContentSlot::Single(t3))
    );
    assert_eq!(state.tab(t1).unwrap().tier(), TabLifecycleTier::T2Hidden);
    assert_eq!(state.tab(t2).unwrap().tier(), TabLifecycleTier::T2Hidden);

    state.activate_tab(t2, &mut engine).unwrap();
    assert_eq!(
        state.window(win).unwrap().slot.unwrap().pair_id(),
        Some(pair_id)
    );
    assert_eq!(state.tab(t2).unwrap().tier(), TabLifecycleTier::T0Focused);
    assert_eq!(
        state.tab(t1).unwrap().tier(),
        TabLifecycleTier::T1VisibleUnfocused
    );

    // Unsplit collapses cleanly to Single(focused) and hides former sibling.
    let kept = state.unsplit(win, &mut engine).unwrap();
    assert_eq!(kept, t2);
    assert_eq!(
        state.window(win).unwrap().slot,
        Some(ContentSlot::Single(t2))
    );
    assert_eq!(state.tab(t1).unwrap().tier(), TabLifecycleTier::T2Hidden);
    assert!(state.split_pair(pair_id).is_none());

    // Re-split (t2, t3) and close one pane -> cleanly collapses to Single(t2) with zero dangling pane!
    let pair2 = state
        .split_tabs(win, t2, t3, SplitOptions::default(), &mut engine)
        .unwrap();
    let surviving = state.close_tab(t3, &mut engine).unwrap();
    assert_eq!(surviving, Some(t2));
    assert_eq!(
        state.window(win).unwrap().slot,
        Some(ContentSlot::Single(t2))
    );
    assert_eq!(state.tab(t2).unwrap().tier(), TabLifecycleTier::T0Focused);
    assert!(state.split_pair(pair2).is_none());
    state.validate_invariants().unwrap();
}

#[test]
fn detach_reattach_and_cross_window_single_live_owner_invariants() {
    let (_clock, mut state, mut engine) = setup();
    let studio_id = state.create_profile("Studio").unwrap();
    let win1 = state.create_window(None).unwrap();

    let t1 = state
        .open_tab(
            win1,
            "https://omasium.dev/left",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let t2 = state
        .open_tab(
            win1,
            "https://omasium.dev/right-draft",
            OpenTabOptions {
                profile_override: Some(studio_id),
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();
    state
        .set_tab_active_draft(t2, true, Some(&mut engine))
        .unwrap();

    let orig_view_t2 = state.tab(t2).unwrap().view_id.unwrap();
    let orig_doc_t2 = state.tab(t2).unwrap().current_document_id.unwrap();
    let live_views_before = engine.live_view_count();

    // Split (t1, t2), then detach t2 into a new Hyprland window.
    let _pair = state
        .split_tabs(win1, t1, t2, SplitOptions::default(), &mut engine)
        .unwrap();
    let detached_win = state.detach_tab(t2, None, &mut engine).unwrap();
    state.validate_invariants().unwrap();

    // Auto-folded rail, zero reload (identical ViewId + DocumentId), preserved profile + draft!
    let dwin = state.window(detached_win).unwrap();
    assert!(dwin.rail_folded);
    assert_eq!(
        dwin.kind,
        WindowKind::Detached {
            source_window: Some(win1),
        }
    );
    assert_eq!(dwin.slot, Some(ContentSlot::Single(t2)));
    assert_eq!(
        state.window(win1).unwrap().slot,
        Some(ContentSlot::Single(t1))
    );
    assert!(!state.window(win1).unwrap().tabs.contains(&t2));
    assert_eq!(state.tab(t2).unwrap().view_id, Some(orig_view_t2));
    assert_eq!(
        state.tab(t2).unwrap().current_document_id,
        Some(orig_doc_t2)
    );
    assert_eq!(state.tab(t2).unwrap().profile_id, studio_id);
    assert!(state.tab(t2).unwrap().lifecycle.active_draft);
    assert_eq!(engine.live_view_count(), live_views_before);
    // Detached window is focused (T0), source window remains visible unfocused (T1).
    assert_eq!(state.tab(t2).unwrap().tier(), TabLifecycleTier::T0Focused);
    assert_eq!(
        state.tab(t1).unwrap().tier(),
        TabLifecycleTier::T1VisibleUnfocused
    );

    // Re-attach detached tab directly into a 2-pane split in win1 -> closes empty detached window!
    state
        .attach_tab(
            t2,
            win1,
            AttachMode::AsSplit {
                axis: SplitAxis::Horizontal,
                ratio: 0.6,
            },
            &mut engine,
        )
        .unwrap();
    state.validate_invariants().unwrap();
    assert!(state.window(detached_win).is_none());
    assert_eq!(state.tab(t2).unwrap().window_id, win1);
    assert_eq!(state.tab(t2).unwrap().view_id, Some(orig_view_t2));
    assert_eq!(
        state.tab(t2).unwrap().current_document_id,
        Some(orig_doc_t2)
    );
    assert_eq!(engine.live_view_count(), live_views_before);
    assert!(matches!(
        state.window(win1).unwrap().slot,
        Some(ContentSlot::Split {
            primary,
            secondary,
            ..
        }) if primary == t1 && secondary == t2
    ));

    // Attempting AttachMode::AsSplit into an already-split window fails atomically
    // without removing the tab from its source window!
    let win2 = state.create_window(None).unwrap();
    let t3 = state
        .open_tab(
            win2,
            "https://omasium.dev/third",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    assert_eq!(
        state.attach_tab(
            t3,
            win1,
            AttachMode::AsSplit {
                axis: SplitAxis::Vertical,
                ratio: 0.5,
            },
            &mut engine,
        ),
        Err(CoreError::WindowAlreadySplit(win1))
    );
    assert_eq!(state.tab(t3).unwrap().window_id, win2);
    assert!(state.window(win2).unwrap().tabs.contains(&t3));

    // Pulling t3 into win1 as an ordinary tab transfers single live ownership cleanly.
    let view_t3 = state.tab(t3).unwrap().view_id.unwrap();
    state.pull_tab_to_window(t3, win1, &mut engine).unwrap();
    assert_eq!(state.tab(t3).unwrap().window_id, win1);
    assert_eq!(state.tab(t3).unwrap().view_id, Some(view_t3));
    assert!(!state.window(win2).unwrap().tabs.contains(&t3));

    // Privacy boundary strictly enforced across windows.
    let priv_win = state.create_private_window().unwrap();
    let priv_tab = state
        .open_tab(
            priv_win,
            "https://omasium.dev/secret",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    assert_eq!(
        state.attach_tab(priv_tab, win1, AttachMode::AsTab, &mut engine),
        Err(CoreError::PrivacyBoundaryViolation {
            tab_id: priv_tab,
            target_window_id: win1,
        })
    );
    assert_eq!(
        state.attach_tab(t3, priv_win, AttachMode::AsTab, &mut engine),
        Err(CoreError::PrivacyBoundaryViolation {
            tab_id: t3,
            target_window_id: priv_win,
        })
    );

    // Detaching a second private tab and closing the detached private window
    // preserves the shared private profile for the remaining private window.
    let priv_tab_2 = state
        .open_tab(
            priv_win,
            "https://omasium.dev/secret-2",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let detached_priv = state.detach_tab(priv_tab_2, None, &mut engine).unwrap();
    state.close_window(detached_priv, &mut engine).unwrap();
    assert!(state.tab(priv_tab).is_some());
    assert!(
        state
            .profile(state.tab(priv_tab).unwrap().profile_id)
            .is_some()
    );

    // Closing a background (currently hidden) split pane dissolves its pair cleanly.
    state.activate_tab(t3, &mut engine).unwrap();
    let bg_close_focus = state.close_tab(t2, &mut engine).unwrap();
    assert_eq!(bg_close_focus, Some(t3));
    assert_eq!(state.tab(t1).unwrap().split_pair_id, None);
    state.validate_invariants().unwrap();
}

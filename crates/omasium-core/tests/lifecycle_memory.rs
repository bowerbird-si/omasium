use omasium_core::{
    BrowserState, CoreError, FakeClock, MemoryPolicy, OpenTabOptions, ProtectionReason,
    SplitOptions, TabLifecycleTier,
};
use omasium_engine::{
    CloseMode, Engine, FakeEngine, InputEvent, RecordedCommand, ScriptedNavigation, TabLifecycleOp,
    WebLifecycleState,
};
use std::sync::Arc;
use std::time::Duration;

fn setup() -> (Arc<FakeClock>, BrowserState, FakeEngine) {
    let clock = Arc::new(FakeClock::default());
    let state = BrowserState::with_clock(clock.clone());
    let engine = FakeEngine::new();
    (clock, state, engine)
}

#[test]
fn auto_hibernation_is_off_by_default_and_t0_to_t3_wake_order_is_enforced() {
    let (clock, mut state, mut engine) = setup();
    assert!(!state.memory_policy().auto_hibernate_enabled);

    let win = state.create_window(None).unwrap();
    let t_bg = state
        .open_tab(
            win,
            "https://omasium.dev/bg",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let t_fg = state
        .open_tab(
            win,
            "https://omasium.dev/fg",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    assert_eq!(state.tab(t_fg).unwrap().tier(), TabLifecycleTier::T0Focused);
    assert_eq!(state.tab(t_bg).unwrap().tier(), TabLifecycleTier::T2Hidden);

    // At 299s (< 300s freeze threshold): neither freezes.
    clock.advance(Duration::from_secs(299));
    let r1 = state.tick_lifecycle(&mut engine).unwrap();
    assert!(r1.freeze_requested.is_empty());
    assert_eq!(state.tab(t_bg).unwrap().tier(), TabLifecycleTier::T2Hidden);

    // At 300s: t_bg freezes to T3; t_fg stays T0.
    clock.advance(Duration::from_secs(1));
    let r2 = state.tick_lifecycle(&mut engine).unwrap();
    assert_eq!(r2.freeze_requested, vec![t_bg]);
    let ev = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(ev.frozen_tabs, vec![t_bg]);
    assert_eq!(state.tab(t_bg).unwrap().tier(), TabLifecycleTier::T3Frozen);
    assert_eq!(state.tab(t_fg).unwrap().tier(), TabLifecycleTier::T0Focused);

    // Advance 24 hours with default policy -> STILL NO automatic hibernation!
    clock.advance(Duration::from_secs(24 * 3600));
    let r3 = state.tick_lifecycle(&mut engine).unwrap();
    assert!(r3.hibernation_requested.is_empty());
    assert_eq!(state.tab(t_bg).unwrap().tier(), TabLifecycleTier::T3Frozen);
    assert_eq!(engine.live_view_count(), 2);

    // Waking T3 -> T0 MUST request SetWebLifecycleState(Active) while hidden,
    // THEN Show, THEN SetFocus(true)!
    engine.clear_recorded_commands();
    let bg_view = state.tab(t_bg).unwrap().view_id.unwrap();
    state.activate_tab(t_bg, &mut engine).unwrap();
    assert_eq!(state.tab(t_bg).unwrap().tier(), TabLifecycleTier::T0Focused);

    let bg_ops: Vec<TabLifecycleOp> = engine
        .recorded_commands()
        .iter()
        .filter_map(|cmd| match cmd {
            RecordedCommand::LifecycleOp { view_id, op } if *view_id == bg_view => Some(*op),
            _ => None,
        })
        .collect();
    let active_pos = bg_ops
        .iter()
        .position(|op| {
            matches!(
                op,
                TabLifecycleOp::SetWebLifecycleState {
                    state: WebLifecycleState::Active,
                    ..
                }
            )
        })
        .expect("thaw command recorded");
    let show_pos = bg_ops
        .iter()
        .position(|op| matches!(op, TabLifecycleOp::Show))
        .expect("Show command recorded");
    let focus_pos = bg_ops
        .iter()
        .position(|op| matches!(op, TabLifecycleOp::SetFocus(true)))
        .expect("SetFocus(true) command recorded");
    assert!(active_pos < show_pos);
    assert!(show_pos < focus_pos);

    // Returning to visible reset the idle clock: hiding again does not immediately freeze.
    state.activate_tab(t_fg, &mut engine).unwrap();
    clock.advance(Duration::from_secs(100));
    let r4 = state.tick_lifecycle(&mut engine).unwrap();
    assert!(r4.freeze_requested.is_empty());
    state.validate_invariants().unwrap();
}

#[test]
fn all_protection_reasons_enforce_freeze_and_hibernate_matrix() {
    let (clock, mut state, mut engine) = setup();
    state.set_memory_policy(MemoryPolicy {
        auto_hibernate_enabled: true,
        ..MemoryPolicy::default()
    });
    let win = state.create_window(None).unwrap();
    let _active = state
        .open_tab(
            win,
            "https://omasium.dev/active",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();

    let open_bg = |state: &mut BrowserState, engine: &mut FakeEngine, slug: &str| {
        state
            .open_tab(
                win,
                format!("https://omasium.dev/{slug}"),
                OpenTabOptions {
                    activate: false,
                    ..OpenTabOptions::default()
                },
                engine,
            )
            .unwrap()
    };

    let t_draft = open_bg(&mut state, &mut engine, "draft");
    let t_audible = open_bg(&mut state, &mut engine, "audible");
    let t_webrtc = open_bg(&mut state, &mut engine, "webrtc");
    let t_download = open_bg(&mut state, &mut engine, "download");
    let t_pip = open_bg(&mut state, &mut engine, "pip");
    let t_loan = open_bg(&mut state, &mut engine, "loan");
    let t_grant = open_bg(&mut state, &mut engine, "grant");
    let t_pinned = open_bg(&mut state, &mut engine, "pinned");
    let t_post = open_bg(&mut state, &mut engine, "post");
    let t_eligible = open_bg(&mut state, &mut engine, "readonly");
    state.process_engine_events(&mut engine).unwrap();

    // Mark each distinct protection reason.
    state
        .set_tab_active_draft(t_draft, true, Some(&mut engine))
        .unwrap();
    state
        .set_tab_audible(t_audible, true, Some(&mut engine))
        .unwrap();
    state
        .set_tab_webrtc(t_webrtc, true, Some(&mut engine))
        .unwrap();
    state
        .set_tab_download_active(t_download, 77, true, Some(&mut engine))
        .unwrap();
    state.set_tab_pip(t_pip, true, Some(&mut engine)).unwrap();
    state
        .add_tab_loan(t_loan, "loan_1", Some(&mut engine))
        .unwrap();
    state
        .add_tab_grant(t_grant, "grant_1", Some(&mut engine))
        .unwrap();
    state.pin_tab(t_pinned, None).unwrap();

    // Give t_post a POST navigation -> NonReplayable (can freeze, cannot hibernate).
    let post_view = state.tab(t_post).unwrap().view_id.unwrap();
    engine
        .script_next_navigation(
            post_view,
            ScriptedNavigation::Commit {
                final_url: None,
                title: "Submitted POST".into(),
                has_post_data: true,
                http_status: Some(200),
            },
        )
        .unwrap();
    state
        .navigate_tab(t_post, "https://omasium.dev/post-submit", &mut engine)
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    // Advance 35 minutes (> both freeze_after 5m and hibernate_after 30m).
    clock.advance(Duration::from_secs(35 * 60));
    let report = state.tick_lifecycle(&mut engine).unwrap();
    state.process_engine_events(&mut engine).unwrap();

    // All 7 hard freeze-blockers remain T2Hidden!
    for (tab_id, expected_reason) in [
        (t_draft, ProtectionReason::ActiveDraft),
        (t_audible, ProtectionReason::Audible),
        (t_webrtc, ProtectionReason::WebRtc),
        (t_download, ProtectionReason::ActiveDownload),
        (t_pip, ProtectionReason::Pip),
        (t_loan, ProtectionReason::ActiveLoan),
        (t_grant, ProtectionReason::ActiveGrant),
    ] {
        assert_eq!(
            state.tab(tab_id).unwrap().tier(),
            TabLifecycleTier::T2Hidden,
            "expected {expected_reason:?} to block freeze & hibernate"
        );
        assert!(
            report
                .skipped_protected
                .iter()
                .any(|(id, reasons)| { *id == tab_id && reasons.contains(&expected_reason) })
        );
    }

    // Pinned tab & POST tab freeze to T3, but are STRICTLY blocked from T4 hibernation!
    assert_eq!(
        state.tab(t_pinned).unwrap().tier(),
        TabLifecycleTier::T3Frozen
    );
    assert_eq!(
        state.tab(t_post).unwrap().tier(),
        TabLifecycleTier::T3Frozen
    );

    // Unprotected read-only tab hibernates cleanly to T4!
    // (Pass 1 froze it, pass 2 saw >=30m and cooperatively closed it.)
    let _r2 = state.tick_lifecycle(&mut engine).unwrap();
    let ev2 = state.process_engine_events(&mut engine).unwrap();
    assert!(
        ev2.hibernated_tabs.contains(&t_eligible)
            || state.tab(t_eligible).unwrap().tier() == TabLifecycleTier::T4Hibernated
    );
    assert_eq!(
        state.tab(t_eligible).unwrap().tier(),
        TabLifecycleTier::T4Hibernated
    );
    assert!(state.tab(t_eligible).unwrap().view_id.is_none());
    assert!(
        state
            .tab(t_eligible)
            .unwrap()
            .lifecycle
            .hibernate_record
            .is_some()
    );

    // Media grace period: stopping audio protects tab for 30s, then allows freeze.
    state
        .set_tab_audible(t_audible, false, Some(&mut engine))
        .unwrap();
    clock.advance(Duration::from_secs(29));
    assert!(
        state
            .tab_protection_reasons(t_audible)
            .unwrap()
            .contains(&ProtectionReason::Audible)
    );
    clock.advance(Duration::from_secs(1));
    assert!(
        !state
            .tab_protection_reasons(t_audible)
            .unwrap()
            .contains(&ProtectionReason::Audible)
    );
    state.validate_invariants().unwrap();
}

#[test]
fn cooperative_close_deferred_on_before_close_beforeunload_and_races() {
    let (clock, mut state, mut engine) = setup();
    let studio_id = state.create_profile("Studio").unwrap();
    let win = state.create_window(None).unwrap();

    let t_fg = state
        .open_tab(
            win,
            "https://omasium.dev/fg",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let t_hib = state
        .open_tab(
            win,
            "https://omasium.dev/hib",
            OpenTabOptions {
                profile_override: Some(studio_id),
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let t_bu = state
        .open_tab(
            win,
            "https://omasium.dev/beforeunload",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let t_race = state
        .open_tab(
            win,
            "https://omasium.dev/race",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    // 1. Deferred close: T4 is entered ONLY after ViewClosed (OnBeforeClose).
    let hib_view = state.tab(t_hib).unwrap().view_id.unwrap();
    engine.set_defer_close(hib_view, true).unwrap();
    engine.clear_recorded_commands();
    state.hibernate_tab(t_hib, &mut engine).unwrap();

    // Verify Cooperative CloseBrowser(false) was issued (never Forced!).
    assert!(engine.recorded_commands().iter().any(|cmd| matches!(
        cmd,
        RecordedCommand::LifecycleOp {
            view_id,
            op: TabLifecycleOp::Close {
                mode: CloseMode::Cooperative,
                ..
            }
        } if *view_id == hib_view
    )));
    // Still NOT T4 until OnBeforeClose (`ViewClosed`) arrives!
    state.process_engine_events(&mut engine).unwrap();
    assert_eq!(state.tab(t_hib).unwrap().tier(), TabLifecycleTier::T2Hidden);
    assert!(state.tab(t_hib).unwrap().view_id.is_some());

    engine.complete_deferred_close(hib_view).unwrap();
    let ev = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(ev.hibernated_tabs, vec![t_hib]);
    assert_eq!(
        state.tab(t_hib).unwrap().tier(),
        TabLifecycleTier::T4Hibernated
    );
    assert_eq!(state.tab(t_hib).unwrap().view_id, None);

    // Waking from T4 creates a fresh ViewId in the tab's original Studio profile!
    state.activate_tab(t_hib, &mut engine).unwrap();
    state.process_engine_events(&mut engine).unwrap();
    let woke_view = state.tab(t_hib).unwrap().view_id.unwrap();
    assert_ne!(woke_view, hib_view);
    assert_eq!(state.tab(t_hib).unwrap().profile_id, studio_id);
    assert_eq!(
        state.tab(t_hib).unwrap().tier(),
        TabLifecycleTier::T0Focused
    );
    state.activate_tab(t_fg, &mut engine).unwrap();

    // 2. Armed beforeunload cancels background hibernation and protects the tab!
    let bu_view = state.tab(t_bu).unwrap().view_id.unwrap();
    engine.set_auto_cancel_background_before_unload(true);
    engine.set_before_unload_handler(bu_view, true).unwrap();
    state.hibernate_tab(t_bu, &mut engine).unwrap();
    let bu_report = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(bu_report.aborted_hibernations, vec![t_bu]);
    assert_eq!(state.tab(t_bu).unwrap().tier(), TabLifecycleTier::T2Hidden);
    assert!(state.tab(t_bu).unwrap().lifecycle.active_draft);
    assert!(matches!(
        state.hibernate_tab(t_bu, &mut engine),
        Err(CoreError::TabProtected { tab_id, .. }) if tab_id == t_bu
    ));

    // 3. Race: deferred freeze completes AFTER user activates tab -> compensating thaw!
    let race_view = state.tab(t_race).unwrap().view_id.unwrap();
    engine.set_defer_freeze(race_view, true).unwrap();
    clock.advance(Duration::from_secs(305));
    let tick = state.tick_lifecycle(&mut engine).unwrap();
    assert!(tick.freeze_requested.contains(&t_race));

    // User focuses t_race before deferred freeze reply arrives!
    state.activate_tab(t_race, &mut engine).unwrap();
    assert_eq!(
        state.tab(t_race).unwrap().tier(),
        TabLifecycleTier::T0Focused
    );

    // Late Frozen reply arrives from engine -> core issues compensating Active + Show!
    engine.complete_deferred_freeze(race_view).unwrap();
    let race_ev = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(race_ev.compensating_thaws, vec![t_race]);
    assert_eq!(
        state.tab(t_race).unwrap().tier(),
        TabLifecycleTier::T0Focused
    );
    assert_eq!(
        engine.view_snapshot(race_view).unwrap().lifecycle_state,
        WebLifecycleState::Active
    );

    // 4. Race: stale activity revision rejected cleanly by engine when input races freeze.
    state.activate_tab(t_fg, &mut engine).unwrap();
    let doc_race = state.tab(t_race).unwrap().current_document_id.unwrap();
    // Simulate out-of-band input arriving on helper before freeze dispatch.
    engine
        .send_input(
            race_view,
            doc_race,
            InputEvent::KeyPress { key: "a".into() },
        )
        .unwrap();
    clock.advance(Duration::from_secs(305));
    let stale_tick = state.tick_lifecycle(&mut engine).unwrap();
    assert!(!stale_tick.freeze_requested.contains(&t_race));
    assert_eq!(
        state.tab(t_race).unwrap().tier(),
        TabLifecycleTier::T2Hidden
    );
    state.process_engine_events(&mut engine).unwrap();

    // 5. Race: focus returns while deferred cooperative close is already irreversible.
    engine.set_defer_close(race_view, true).unwrap();
    state.hibernate_tab(t_race, &mut engine).unwrap();
    state.activate_tab(t_race, &mut engine).unwrap();
    engine.complete_deferred_close(race_view).unwrap();
    let reopen_ev = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(reopen_ev.reopened_after_close, vec![t_race]);
    assert_eq!(
        state.tab(t_race).unwrap().tier(),
        TabLifecycleTier::T0Focused
    );
    assert_ne!(state.tab(t_race).unwrap().view_id, Some(race_view));
    state.validate_invariants().unwrap();
}

#[test]
fn t5_cold_restore_split_freeze_together_and_soft_live_cap_lru() {
    let (clock, mut state, mut engine) = setup();
    let win = state.create_window(None).unwrap();

    // Cold restore creates T5Cold tabs with ZERO live engine views.
    let cold1 = state
        .restore_cold_tab(win, "https://omasium.dev/cold1", "Cold 1", None)
        .unwrap();
    let cold2 = state
        .restore_cold_tab(win, "https://omasium.dev/cold2", "Cold 2", None)
        .unwrap();
    assert_eq!(engine.live_view_count(), 0);
    assert_eq!(state.tab(cold1).unwrap().tier(), TabLifecycleTier::T5Cold);
    assert_eq!(state.tab(cold2).unwrap().tier(), TabLifecycleTier::T5Cold);

    // Activating cold1 wakes only cold1; cold2 stays T5Cold.
    state.activate_tab(cold1, &mut engine).unwrap();
    state.process_engine_events(&mut engine).unwrap();
    assert_eq!(engine.live_view_count(), 1);
    assert_eq!(
        state.tab(cold1).unwrap().tier(),
        TabLifecycleTier::T0Focused
    );
    assert_eq!(state.tab(cold2).unwrap().tier(), TabLifecycleTier::T5Cold);

    // Split pair (s1, s2): while active neither freezes; switching away freezes BOTH together!
    let s1 = state
        .open_tab(
            win,
            "https://omasium.dev/s1",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let s2 = state
        .open_tab(
            win,
            "https://omasium.dev/s2",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();
    state
        .split_tabs(win, s1, s2, SplitOptions::default(), &mut engine)
        .unwrap();
    clock.advance(Duration::from_secs(600));
    let active_split_tick = state.tick_lifecycle(&mut engine).unwrap();
    assert!(!active_split_tick.freeze_requested.contains(&s1));
    assert!(!active_split_tick.freeze_requested.contains(&s2));

    // Switch back to cold1 -> both s1 and s2 enter T2Hidden and freeze together after 5 min.
    state.activate_tab(cold1, &mut engine).unwrap();
    clock.advance(Duration::from_secs(300));
    let hidden_split_tick = state.tick_lifecycle(&mut engine).unwrap();
    assert!(hidden_split_tick.freeze_requested.contains(&s1));
    assert!(hidden_split_tick.freeze_requested.contains(&s2));
    state.process_engine_events(&mut engine).unwrap();
    assert_eq!(state.tab(s1).unwrap().tier(), TabLifecycleTier::T3Frozen);
    assert_eq!(state.tab(s2).unwrap().tier(), TabLifecycleTier::T3Frozen);

    // Soft live cap (`max_live_tabs = 2`) with `auto_hibernate_enabled = true`:
    // LRU eligible tab hibernates while protected tabs remain live even over cap!
    state.set_memory_policy(MemoryPolicy {
        auto_hibernate_enabled: true,
        max_live_tabs: 2,
        hibernate_after: Some(Duration::from_secs(99999)),
        ..MemoryPolicy::default()
    });
    state
        .set_tab_active_draft(s1, true, Some(&mut engine))
        .unwrap();
    let cap_tick = state.tick_lifecycle(&mut engine).unwrap();
    assert!(cap_tick.hibernation_requested.contains(&s2));
    assert!(!cap_tick.hibernation_requested.contains(&s1));
    state.process_engine_events(&mut engine).unwrap();
    assert_eq!(
        state.tab(s2).unwrap().tier(),
        TabLifecycleTier::T4Hibernated
    );
    assert_eq!(state.tab(s1).unwrap().tier(), TabLifecycleTier::T3Frozen);
    state.validate_invariants().unwrap();
}

#[test]
fn engine_signal_events_and_host_crash_recovery() {
    let (clock, mut state, mut engine) = setup();
    let win = state.create_window(None).unwrap();
    let t_fg = state
        .open_tab(
            win,
            "https://omasium.dev/fg",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let t_sig = state
        .open_tab(
            win,
            "https://omasium.dev/sig",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    let sig_view = state.tab(t_sig).unwrap().view_id.unwrap();
    let sig_doc = state.tab(t_sig).unwrap().current_document_id.unwrap();

    // Inject media, download, and draft signals through engine events.
    engine
        .inject_media_activity(sig_view, true, true, true)
        .unwrap();
    engine.inject_download_state(sig_view, 101, true).unwrap();
    engine.inject_draft_hint(sig_view, sig_doc, true).unwrap();
    state.process_engine_events(&mut engine).unwrap();

    let reasons = state.tab_protection_reasons(t_sig).unwrap();
    assert!(reasons.contains(&ProtectionReason::Audible));
    assert!(reasons.contains(&ProtectionReason::WebRtc));
    assert!(reasons.contains(&ProtectionReason::Pip));
    assert!(reasons.contains(&ProtectionReason::ActiveDownload));
    assert!(reasons.contains(&ProtectionReason::ActiveDraft));

    // A false DraftHintChanged cannot clear an existing draft mark (docs/memory.md §2.3),
    // and a stale DocumentId hint is ignored.
    engine.inject_draft_hint(sig_view, sig_doc, false).unwrap();
    engine
        .inject_draft_hint(sig_view, omasium_engine::DocumentId::new(9999), true)
        .unwrap();
    let ev = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(ev.ignored_stale_events, 1);
    assert!(state.tab(t_sig).unwrap().lifecycle.active_draft);

    // Clear media/download and verify host crash recovery recreates contexts and views.
    engine
        .inject_media_activity(sig_view, false, false, false)
        .unwrap();
    engine.inject_download_state(sig_view, 101, false).unwrap();
    state.process_engine_events(&mut engine).unwrap();
    clock.advance(Duration::from_secs(60));

    let affected = engine.inject_host_crash();
    assert_eq!(affected.len(), 2);
    let crash_ev = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(crash_ev.crashed_tabs.len(), 2);
    assert!(state.tab(t_fg).unwrap().crashed);
    assert_eq!(state.tab(t_fg).unwrap().view_id, None);
    assert_eq!(state.tab(t_fg).unwrap().tier(), TabLifecycleTier::T5Cold);

    // Activating the crashed tab cleanly recreates context + fresh view on the new host!
    state.activate_tab(t_fg, &mut engine).unwrap();
    state.process_engine_events(&mut engine).unwrap();
    assert!(!state.tab(t_fg).unwrap().crashed);
    assert!(state.tab(t_fg).unwrap().view_id.is_some());
    assert_eq!(state.tab(t_fg).unwrap().tier(), TabLifecycleTier::T0Focused);
    state.validate_invariants().unwrap();
}

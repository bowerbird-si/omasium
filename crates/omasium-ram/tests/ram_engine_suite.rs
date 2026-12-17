//! Deterministic benchmark and regression test suite for `omasium-ram`
//! (`BWB-1566`–`BWB-1569`, `BWB-1572`–`BWB-1574`, `BWB-1576`).
//!
//! Exercises 30-tab and 50-tab browsing sessions over `BrowserState` +
//! `FakeEngine` + `FakeClock` (`MockClock`) + `MockMemorySource`.

use omasium_config::{
    MemoryConfig, OmasiumConfig, ProtectPinnedMode, SiteMemoryPolicy, SiteRuleConfig,
};
use omasium_core::{
    BrowserState, Clock, FakeClock as MockClock, OpenTabOptions, ProtectionReason, SplitOptions,
    TabId, TabLifecycleTier,
};
use omasium_engine::{
    CloseMode, FakeEngine, RecordedCommand, ScriptedNavigation, TabLifecycleOp, WebLifecycleState,
};
use omasium_ram::{
    AGENTS_SLICE, AgentSliceBudget, ArchitectureTarget, CacheTrimLevel, CgroupLimit,
    CgroupMemorySample, ConfinedCommandSpec, ConfinementError, ConfinementRole, DisplayScale,
    FootprintEstimate, HUMAN_SLICE, LadderStage, LinuxMemorySource, MIB, MemoryPreset,
    MockMemorySource, PressureLevel, ProfileCacheBudget, PsiMemorySample, RamDirective, RamEngine,
    RamPolicy, RamPolicyOverrides, RegressionScenario, STRIPPED_DBUS_ENV_VAR, ScheduledTransition,
    SystemMemorySource, TabProtection, WorkerAdmissionDecision, validate_cdp_method,
    verify_single_cgroup_confinement,
};
use std::sync::Arc;
use std::time::Duration;

fn make_session(
    policy: RamPolicy,
    source: MockMemorySource,
) -> (
    Arc<MockClock>,
    BrowserState,
    FakeEngine,
    RamEngine<MockMemorySource>,
) {
    let clock = Arc::new(MockClock::default());
    let mut state = BrowserState::with_clock(clock.clone());
    state.set_memory_policy(policy.to_core_policy());
    let engine = FakeEngine::new();
    let ram = RamEngine::new(source, policy);
    (clock, state, engine, ram)
}

fn open_bg_tab(
    state: &mut BrowserState,
    engine: &mut FakeEngine,
    win: omasium_core::WindowId,
    url: &str,
) -> TabId {
    state
        .open_tab(
            win,
            url,
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            engine,
        )
        .expect("open background tab")
}

// ---------------------------------------------------------------------------
// 1. 30-tab session: T0 -> T1 -> T2 -> T3 -> T4 -> T5 + instant wake restore
// ---------------------------------------------------------------------------

#[test]
fn thirty_tab_session_exercises_t0_through_t5_and_instant_wake_restore() {
    let policy = RamPolicy::from_config(
        &MemoryConfig::default(),
        MemoryPreset::Balanced,
        16 * 1024,
        &RamPolicyOverrides {
            auto_hibernate_enabled: Some(true),
            freeze_after_secs: Some(Some(300)),
            hibernate_after_secs: Some(Some(1800)),
            max_active_renderers: Some(16),
            max_freezes_per_tick: Some(4),
            max_hibernations_per_tick: Some(2),
            ..RamPolicyOverrides::default()
        },
    );
    let (clock, mut state, mut engine, mut ram) =
        make_session(policy, MockMemorySource::asahi_16gib_normal());

    let studio_profile = state.create_profile("Studio").unwrap();
    let win = state.create_window(None).unwrap();

    // Primary active tab (T0) + split sibling (T1).
    let t_primary = state
        .open_tab(
            win,
            "https://omasium.dev/main-doc",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let t_split = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://omasium.dev/split-ref",
    );
    state
        .split_tabs(
            win,
            t_primary,
            t_split,
            SplitOptions {
                focused: omasium_core::SplitPane::Primary,
                ..SplitOptions::default()
            },
            &mut engine,
        )
        .unwrap();

    // 25 visited background tabs (T2), including one bound to the Studio profile.
    let mut bg_tabs = Vec::new();
    for i in 0..25 {
        clock.advance(Duration::from_secs(1));
        let profile_override = if i == 0 { Some(studio_profile) } else { None };
        let tid = state
            .open_tab(
                win,
                format!("https://docs.example.org/article-{i}"),
                OpenTabOptions {
                    profile_override,
                    activate: false,
                    ..OpenTabOptions::default()
                },
                &mut engine,
            )
            .unwrap();
        bg_tabs.push(tid);
    }

    // 3 cold restored session tabs (T5) consuming zero live views.
    let mut cold_tabs = Vec::new();
    for i in 0..3 {
        let tid = state
            .restore_cold_tab(
                win,
                format!("https://archive.example.org/cold-{i}"),
                format!("Cold Article {i}"),
                None,
            )
            .unwrap();
        cold_tabs.push(tid);
    }
    state.process_engine_events(&mut engine).unwrap();

    assert_eq!(state.tabs().len(), 30);
    assert_eq!(
        state.tab(t_primary).unwrap().tier(),
        TabLifecycleTier::T0Focused
    );
    assert_eq!(
        state.tab(t_split).unwrap().tier(),
        TabLifecycleTier::T1VisibleUnfocused
    );
    assert_eq!(
        state.tab(cold_tabs[0]).unwrap().tier(),
        TabLifecycleTier::T5Cold
    );
    assert!(state.tab(cold_tabs[0]).unwrap().view_id.is_none());

    // First tick immediately enforces Phase 3 E4: retire GPU surface pools for all 25 hidden T2 tabs.
    let (r0, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    let retired_count = r0
        .directives
        .iter()
        .filter(|d| matches!(d, RamDirective::RetireHiddenSurfacePool { .. }))
        .count();
    assert_eq!(
        retired_count, 25,
        "all 25 hidden T2 views must retire GPU pools immediately (E4)"
    );
    assert!(!ram.is_surface_pool_retired(&state, t_primary));
    assert!(!ram.is_surface_pool_retired(&state, t_split));
    assert!(ram.is_surface_pool_retired(&state, bg_tabs[0]));

    // Focusing split pane exchanges T0 <-> T1 cleanly.
    state
        .focus_split_pane(win, omasium_core::SplitPane::Secondary, &mut engine)
        .unwrap();
    assert_eq!(
        state.tab(t_split).unwrap().tier(),
        TabLifecycleTier::T0Focused
    );
    assert_eq!(
        state.tab(t_primary).unwrap().tier(),
        TabLifecycleTier::T1VisibleUnfocused
    );

    // Advance 305 seconds (> freeze_after 300s): ticks freeze up to max_freezes_per_tick=4 per tick in LRU order.
    clock.advance(Duration::from_secs(305));
    let (r_freeze_1, ev_freeze_1) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_freeze_1.freeze_requested.len(), 4);
    assert_eq!(r_freeze_1.freeze_requested, bg_tabs[0..4]);
    assert_eq!(ev_freeze_1.frozen_tabs, bg_tabs[0..4]);
    assert!(
        r_freeze_1
            .directives
            .iter()
            .all(|d| !d.is_synthetic_cdp_pressure())
    );

    // Next tick freezes the next 4 LRU tabs and starts hibernating oldest T3 tabs (live_human=27 > max_active_renderers=16).
    clock.advance(Duration::from_secs(5));
    let (r_step_2, ev_step_2) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_step_2.freeze_requested.len(), 4);
    assert_eq!(r_step_2.hibernation_requested.len(), 2);
    assert_eq!(r_step_2.hibernation_requested, bg_tabs[0..2]);
    assert_eq!(ev_step_2.hibernated_tabs, bg_tabs[0..2]);

    // Verify cooperative CloseBrowser(false) was used — NEVER CloseMode::Forced!
    let saw_forced_close = engine.recorded_commands().iter().any(|cmd| {
        matches!(
            cmd,
            RecordedCommand::LifecycleOp {
                op: TabLifecycleOp::Close {
                    mode: CloseMode::Forced,
                    ..
                },
                ..
            }
        )
    });
    assert!(
        !saw_forced_close,
        "routine hibernation must NEVER use CloseBrowser(true)"
    );

    // bg_tabs[0] (Studio profile) is now T4Hibernated with bounded restore metadata.
    let hib_tab = state.tab(bg_tabs[0]).unwrap();
    assert_eq!(hib_tab.tier(), TabLifecycleTier::T4Hibernated);
    assert!(hib_tab.view_id.is_none());
    let rec = hib_tab
        .lifecycle
        .hibernate_record
        .as_ref()
        .expect("HibernateRecord stored");
    assert_eq!(rec.url, "https://docs.example.org/article-0");
    assert_eq!(rec.profile_id, studio_profile);

    // bg_tabs[2] is T3Frozen with live view and committed DocumentId intact.
    assert_eq!(
        state.tab(bg_tabs[2]).unwrap().tier(),
        TabLifecycleTier::T3Frozen
    );
    let frozen_view = state.tab(bg_tabs[2]).unwrap().view_id.unwrap();
    let frozen_doc = state.tab(bg_tabs[2]).unwrap().current_document_id;
    assert!(frozen_doc.is_some());

    // Instant wake-on-activate T3 -> T0 (zero reload, DocumentId preserved, exact thaw -> Show -> SetFocus order!).
    engine.clear_recorded_commands();
    let wake_t3 = ram
        .wake_and_activate_tab(&mut state, bg_tabs[2], &mut engine)
        .unwrap();
    assert_eq!(wake_t3.from_tier, TabLifecycleTier::T3Frozen);
    assert_eq!(wake_t3.to_tier, TabLifecycleTier::T0Focused);
    assert!(!wake_t3.required_reload);
    assert_eq!(wake_t3.view_id, Some(frozen_view));
    assert_eq!(
        state.tab(bg_tabs[2]).unwrap().current_document_id,
        frozen_doc,
        "T3 -> T0 wake must preserve exact live document without reload (E1)"
    );

    let ops: Vec<TabLifecycleOp> = engine
        .recorded_commands()
        .iter()
        .filter_map(|c| match c {
            RecordedCommand::LifecycleOp { view_id, op } if *view_id == frozen_view => Some(*op),
            _ => None,
        })
        .collect();
    let thaw_pos = ops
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
        .expect("thaw before show");
    let show_pos = ops
        .iter()
        .position(|op| matches!(op, TabLifecycleOp::Show))
        .expect("show after thaw");
    let focus_pos = ops
        .iter()
        .position(|op| matches!(op, TabLifecycleOp::SetFocus(true)))
        .expect("focus after show");
    assert!(thaw_pos < show_pos && show_pos < focus_pos);

    // Switching away from the split pair transitioned BOTH split panes to T2Hidden.
    assert_eq!(
        state.tab(t_primary).unwrap().tier(),
        TabLifecycleTier::T2Hidden
    );
    assert_eq!(
        state.tab(t_split).unwrap().tier(),
        TabLifecycleTier::T2Hidden
    );

    // Wake T4 -> T0 restores URL, zoom, scroll_y metadata and preserves Studio profile.
    clock.advance(Duration::from_secs(1));
    let wake_t4 = ram
        .wake_and_activate_tab(&mut state, bg_tabs[0], &mut engine)
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();
    assert_eq!(wake_t4.from_tier, TabLifecycleTier::T4Hibernated);
    assert_eq!(wake_t4.to_tier, TabLifecycleTier::T0Focused);
    assert!(wake_t4.required_reload);
    assert!(wake_t4.had_hibernate_record);
    assert_eq!(wake_t4.restored_url, "https://docs.example.org/article-0");
    assert_eq!(wake_t4.restore_zoom, 1.0);
    assert_eq!(wake_t4.restore_scroll_y, 0.0);
    assert_eq!(state.tab(bg_tabs[0]).unwrap().profile_id, studio_profile);

    // Re-hiding bg_tabs[2] after its reveal MUST re-emit E4 RetireHiddenSurfacePool on the next tick.
    let (r_rehide, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert!(
        r_rehide
            .directives
            .contains(&RamDirective::RetireHiddenSurfacePool {
                tab_id: bg_tabs[2],
                view_id: frozen_view,
            }),
        "re-hidden tab must immediately retire its newly allocated GPU surface pool (E4)"
    );

    // Wake T5 -> T0 materializes cold metadata tab on first activation.
    let wake_t5 = ram
        .wake_and_activate_tab(&mut state, cold_tabs[0], &mut engine)
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();
    assert_eq!(wake_t5.from_tier, TabLifecycleTier::T5Cold);
    assert_eq!(wake_t5.to_tier, TabLifecycleTier::T0Focused);
    assert!(wake_t5.view_id.is_some());

    // Explainability API returns structured explanations & valid JSON for About / CLI.
    let exp_focused = ram.explain_tab_memory(&state, cold_tabs[0]).unwrap();
    assert_eq!(exp_focused.tier, TabLifecycleTier::T0Focused);
    assert!(exp_focused.next_transition.is_none());

    let exp_cold = ram.explain_tab_memory(&state, cold_tabs[1]).unwrap();
    assert_eq!(exp_cold.tier, TabLifecycleTier::T5Cold);
    assert!(!exp_cold.has_live_view);

    let exp_frozen = ram.explain_tab_memory(&state, bg_tabs[10]).unwrap();
    assert_eq!(exp_frozen.tier, TabLifecycleTier::T3Frozen);
    assert!(exp_frozen.idle_duration.is_some());
    assert_eq!(
        exp_frozen.next_transition.map(|n| n.transition),
        Some(ScheduledTransition::HibernateToT4)
    );

    let exp_hidden = ram.explain_tab_memory(&state, bg_tabs[15]).unwrap();
    assert_eq!(exp_hidden.tier, TabLifecycleTier::T2Hidden);
    assert!(exp_hidden.idle_duration.is_some());
    assert_eq!(
        exp_hidden.next_transition.map(|n| n.transition),
        Some(ScheduledTransition::FreezeToT3)
    );

    let status = ram.memory_status(&state);
    assert!(status.synthetic_cdp_pressure_disabled);
    assert_eq!(status.tier_counts.total_tabs, 30);
    let json = serde_json::to_string(&status).expect("status serializes cleanly to JSON");
    assert!(json.contains("\"synthetic_cdp_pressure_disabled\":true"));

    state.validate_invariants().unwrap();
}

// ---------------------------------------------------------------------------
// 2. Zero false eviction for ALL protection classes under Critical pressure
// ---------------------------------------------------------------------------

#[test]
fn zero_false_eviction_across_all_protection_classes_even_under_critical_psi() {
    let mut cfg = OmasiumConfig::default();
    cfg.memory.protect_pinned = ProtectPinnedMode::FreezeOnly;
    cfg.sites.insert(
        "meet.google.com".to_owned(),
        SiteRuleConfig {
            memory: Some(SiteMemoryPolicy::KeepAwake),
            ..SiteRuleConfig::default()
        },
    );
    cfg.sites.insert(
        "github.com".to_owned(),
        SiteRuleConfig {
            memory: Some(SiteMemoryPolicy::FreezeOnly),
            ..SiteRuleConfig::default()
        },
    );

    let policy = RamPolicy::from_omasium_config(
        &cfg,
        MemoryPreset::Balanced,
        16 * 1024,
        &RamPolicyOverrides {
            max_freezes_per_tick: Some(3),
            max_hibernations_per_tick: Some(2),
            interaction_grace_secs: Some(60),
            ..RamPolicyOverrides::default()
        },
    );
    let source = MockMemorySource::asahi_16gib_normal();
    let (clock, mut state, mut engine, mut ram) = make_session(policy, source);
    engine.set_auto_cancel_background_before_unload(true);

    // Hard E2 invariant check.
    assert!(!ram.allows_synthetic_cdp_pressure());
    assert!(validate_cdp_method("Memory.simulatePressureNotification").is_err());

    let win = state.create_window(None).unwrap();
    let priv_win = state.create_private_window().unwrap();

    // Visible split pair: T0 focused + T1 visible split sibling.
    let t_active = state
        .open_tab(
            win,
            "https://omasium.dev/active",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let t_split = open_bg_tab(&mut state, &mut engine, win, "https://omasium.dev/split");
    state
        .split_tabs(
            win,
            t_active,
            t_split,
            SplitOptions {
                focused: omasium_core::SplitPane::Primary,
                ..SplitOptions::default()
            },
            &mut engine,
        )
        .unwrap();

    // All hard-protected background classes (must NEVER freeze or hibernate):
    let t_draft = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://app.example.org/editor",
    );
    let t_audio = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://music.example.org/stream",
    );
    let t_webrtc = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://call.example.org/room",
    );
    let t_download = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://files.example.org/iso",
    );
    let t_pip = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://video.example.org/pip",
    );
    let t_grant = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://work.example.org/agent",
    );
    let t_loan = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://docs.example.org/loaned",
    );
    let t_localhost = open_bg_tab(&mut state, &mut engine, win, "http://localhost:3000/dev");
    let t_loopback = open_bg_tab(&mut state, &mut engine, win, "http://127.0.0.1:5173/vite");
    let t_ipv6_local = open_bg_tab(&mut state, &mut engine, win, "http://[::1]:8080/api");
    let t_site_keep = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://meet.google.com/abc-def",
    );
    let t_recent = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://recent.example.org/tab",
    );

    // Freeze-only / non-hibernatable classes (may T3 freeze, must NEVER T4 hibernate):
    let t_pinned = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://pin.example.org/inbox",
    );
    let t_site_freeze_only = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://github.com/bowerbird-si/omarchy-browser",
    );
    let t_post = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://forms.example.org/submit",
    );
    let t_beforeunload = open_bg_tab(
        &mut state,
        &mut engine,
        win,
        "https://unsaved.example.org/compose",
    );
    let _t_priv_fg = state
        .open_tab(
            priv_win,
            "https://private.example.org/fg",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let t_priv_bg = open_bg_tab(
        &mut state,
        &mut engine,
        priv_win,
        "https://private.example.org/bg",
    );
    // Return focus to main window so t_active/t_split remain T0/T1.
    state.focus_window(win, &mut engine).unwrap();

    // 8 ordinary unprotected background tabs (MUST freeze & hibernate under Critical pressure).
    let mut unprotected = Vec::new();
    for i in 0..8 {
        unprotected.push(open_bg_tab(
            &mut state,
            &mut engine,
            win,
            &format!("https://read.example.org/post-{i}"),
        ));
    }
    state.process_engine_events(&mut engine).unwrap();

    // Arm protections.
    state
        .set_tab_active_draft(t_draft, true, Some(&mut engine))
        .unwrap();
    state
        .set_tab_audible(t_audio, true, Some(&mut engine))
        .unwrap();
    state
        .set_tab_webrtc(t_webrtc, true, Some(&mut engine))
        .unwrap();
    state
        .set_tab_download_active(t_download, 99, true, Some(&mut engine))
        .unwrap();
    state.set_tab_pip(t_pip, true, Some(&mut engine)).unwrap();
    state
        .add_tab_grant(t_grant, "grant_cli_1", Some(&mut engine))
        .unwrap();
    state
        .add_tab_loan(t_loan, "loan_sel_1", Some(&mut engine))
        .unwrap();
    state.pin_tab(t_pinned, None).unwrap();

    // Arm POST document on t_post.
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
        .navigate_tab(t_post, "https://forms.example.org/submit-done", &mut engine)
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    // Arm beforeunload handler on t_beforeunload.
    let bu_view = state.tab(t_beforeunload).unwrap().view_id.unwrap();
    engine.set_before_unload_handler(bu_view, true).unwrap();

    // Advance past initial interaction grace for all tabs, EXCEPT record a fresh interaction on t_recent.
    clock.advance(Duration::from_secs(120));
    ram.record_user_interaction(t_recent, clock.now_monotonic());

    // Inject sustained Critical memory pressure (3% headroom + full=18% PSI).
    ram.source()
        .set_sample(MockMemorySource::sample_asahi_16gib(0.03, 28.0, 18.0));

    // Run 12 bounded ticks spaced 4s apart (total 48s < 60s interaction grace for t_recent!).
    let mut last_report = None;
    for _ in 0..12 {
        clock.advance(Duration::from_secs(4));
        let (rep, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
        assert_eq!(rep.pressure.current_level, PressureLevel::Critical);
        assert!(rep.freeze_requested.len() <= 3);
        assert!(rep.hibernation_requested.len() <= 2);
        last_report = Some(rep);
    }

    // 1. ZERO false evictions across all hard-protected classes!
    assert_eq!(
        state.tab(t_active).unwrap().tier(),
        TabLifecycleTier::T0Focused
    );
    assert_eq!(
        state.tab(t_split).unwrap().tier(),
        TabLifecycleTier::T1VisibleUnfocused
    );
    for (tid, label) in [
        (t_draft, "dirty draft"),
        (t_audio, "playing audio"),
        (t_webrtc, "WebRTC"),
        (t_download, "active download"),
        (t_pip, "PiP"),
        (t_grant, "active agent grant"),
        (t_loan, "active loan"),
        (t_localhost, "localhost dev server"),
        (t_loopback, "127.0.0.1 dev server"),
        (t_ipv6_local, "[::1] dev server"),
        (t_site_keep, "site keep_awake"),
        (t_recent, "recent user interaction grace"),
    ] {
        assert_eq!(
            state.tab(tid).unwrap().tier(),
            TabLifecycleTier::T2Hidden,
            "hard-protected tab ({label}) must remain live and unfrozen"
        );
        assert!(state.tab(tid).unwrap().view_id.is_some());
    }

    // 2. Freeze-only / non-replayable / beforeunload tabs NEVER hibernate to T4!
    for (tid, label) in [
        (t_pinned, "pinned tab (freeze_only)"),
        (t_site_freeze_only, "github.com (freeze_only)"),
        (t_post, "POST non-replayable"),
        (t_priv_bg, "private background tab"),
        (t_beforeunload, "beforeunload cancelled"),
    ] {
        assert_ne!(
            state.tab(tid).unwrap().tier(),
            TabLifecycleTier::T4Hibernated,
            "hibernate-protected tab ({label}) must NEVER hibernate to T4"
        );
        assert!(state.tab(tid).unwrap().view_id.is_some());
    }
    assert!(
        state.tab(t_beforeunload).unwrap().lifecycle.active_draft,
        "cancelled beforeunload must protect tab as ActiveDraft"
    );

    // 3. Every ordinary unprotected tab was cleanly hibernated to T4!
    for tid in unprotected {
        assert_eq!(
            state.tab(tid).unwrap().tier(),
            TabLifecycleTier::T4Hibernated
        );
        assert!(state.tab(tid).unwrap().view_id.is_none());
    }

    // 4. Critical pressure with only protected tabs left MUST surface unresolved_pressure!
    let final_rep = last_report.unwrap();
    assert!(final_rep.unresolved_pressure);
    assert!(final_rep.unresolved_protected_count >= 12);

    // 5. Explainability API accurately reports protection reasons.
    let exp_local = ram.explain_tab_memory(&state, t_localhost).unwrap();
    assert!(
        exp_local
            .protections
            .contains(&TabProtection::LocalhostDevOrigin)
    );
    assert!(exp_local.summary.contains("localhost"));

    let exp_split = ram.explain_tab_memory(&state, t_split).unwrap();
    assert!(
        exp_split
            .protections
            .contains(&TabProtection::VisibleSplitPane)
    );

    let exp_grant = ram.explain_tab_memory(&state, t_grant).unwrap();
    assert!(
        exp_grant
            .protections
            .contains(&TabProtection::Core(ProtectionReason::ActiveGrant))
    );

    // 6. Once t_recent's interaction grace expires (> 60s), it becomes eligible and freezes!
    clock.advance(Duration::from_secs(20));
    let (rep_after_grace, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert!(rep_after_grace.freeze_requested.contains(&t_recent));
    assert_eq!(
        state.tab(t_recent).unwrap().tier(),
        TabLifecycleTier::T3Frozen
    );

    // 7. Verify ProtectPinnedMode::KeepAwake blocks freezing pinned tabs too.
    let mut keep_pinned_policy = ram.policy().clone();
    keep_pinned_policy.protect_pinned = ProtectPinnedMode::KeepAwake;
    ram.set_policy(keep_pinned_policy);
    let exp_pinned = ram.explain_tab_memory(&state, t_pinned).unwrap();
    assert!(
        exp_pinned
            .freeze_blockers
            .contains(&TabProtection::PinnedKeepAwake)
    );

    state.validate_invariants().unwrap();
}

// ---------------------------------------------------------------------------
// 3. PSI hysteresis, strict ladder ordering, per-tick caps & suspend reset
// ---------------------------------------------------------------------------

#[test]
fn psi_hysteresis_and_strict_ordered_bounded_ladder_execution() {
    let policy = RamPolicy::from_config(
        &MemoryConfig::default(),
        MemoryPreset::Balanced,
        16 * 1024,
        &RamPolicyOverrides {
            max_freezes_per_tick: Some(2),
            max_hibernations_per_tick: Some(1),
            interaction_grace_secs: Some(30),
            ..RamPolicyOverrides::default()
        },
    );
    let (clock, mut state, mut engine, mut ram) =
        make_session(policy, MockMemorySource::asahi_16gib_normal());

    // Create a second idle profile to verify Stage 5 ReleaseIdleProfileServices.
    let idle_profile = state.create_profile("IdleWork").unwrap();
    let win = state.create_window(None).unwrap();
    let _fg = state
        .open_tab(
            win,
            "https://omasium.dev/home",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let mut bg = Vec::new();
    for i in 0..10 {
        clock.advance(Duration::from_secs(1));
        bg.push(open_bg_tab(
            &mut state,
            &mut engine,
            win,
            &format!("https://news.example.org/{i}"),
        ));
    }
    state.process_engine_events(&mut engine).unwrap();
    clock.advance(Duration::from_secs(45)); // Past 30s interaction grace, well under 300s normal freeze.

    // Establish baseline tick (Normal): retires E4 pools, freezes 0 tabs.
    let (r_base, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_base.pressure.current_level, PressureLevel::Normal);
    assert!(r_base.freeze_requested.is_empty());
    assert!(r_base.hibernation_requested.is_empty());

    // Brief 1-sample High PSI spike -> MUST NOT flap out of Normal or freeze early!
    clock.advance(Duration::from_secs(2));
    ram.source()
        .set_sample(MockMemorySource::sample_asahi_16gib(0.28, 19.0, 5.0));
    let (r_spike, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_spike.pressure.raw_sample_level, PressureLevel::High);
    assert_eq!(r_spike.pressure.current_level, PressureLevel::Normal);
    assert!(r_spike.freeze_requested.is_empty());
    assert!(r_spike.hibernation_requested.is_empty());

    // Returns to Normal on next sample -> pending escalation clears.
    clock.advance(Duration::from_secs(2));
    ram.source()
        .set_sample(MockMemorySource::sample_asahi_16gib(0.35, 0.5, 0.0));
    let (r_clear, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_clear.pressure.current_level, PressureLevel::Normal);

    // Sustained High PSI over 2 consecutive samples -> escalates cleanly to High!
    clock.advance(Duration::from_secs(2));
    ram.source()
        .set_sample(MockMemorySource::sample_asahi_16gib(0.22, 18.0, 4.0));
    let (r_hi_1, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_hi_1.pressure.current_level, PressureLevel::Normal);

    clock.advance(Duration::from_secs(2));
    let (r_hi_2, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_hi_2.pressure.current_level, PressureLevel::High);
    assert!(
        r_hi_2.stages_executed.is_sorted(),
        "ladder stages must run in strict ascending order"
    );
    assert_eq!(
        r_hi_2.stages_executed,
        vec![
            LadderStage::Stage1RetireHiddenSurfaces,
            LadderStage::Stage2TrimCaches,
            LadderStage::Stage3FreezeBackground,
            LadderStage::Stage4HibernateBackground,
        ]
    );
    assert!(
        r_hi_2
            .directives
            .contains(&RamDirective::DeferNewAgentWorkers)
    );
    assert!(
        r_hi_2
            .directives
            .contains(&RamDirective::TrimDecodedCaches {
                level: CacheTrimLevel::Aggressive
            })
    );
    // Bounded per-tick freeze cap=2; freeze-before-hibernate keeps hib=0 on first High tick.
    assert_eq!(r_hi_2.freeze_requested.len(), 2);
    assert_eq!(r_hi_2.hibernation_requested.len(), 0);

    // Calling tick 1s later (< 2s action_cooldown) is rate-limited!
    clock.advance(Duration::from_secs(1));
    let (r_cool, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert!(r_cool.cooldown_active);
    assert!(r_cool.freeze_requested.is_empty());
    assert!(r_cool.hibernation_requested.is_empty());

    // Escalate to sustained Critical (cgroup-constrained + full=14%) after cooldown.
    clock.advance(Duration::from_secs(2));
    let mut crit_sample = MockMemorySource::sample_asahi_16gib(0.20, 24.0, 14.0);
    crit_sample.cgroup = Some(CgroupMemorySample {
        cgroup_path: "/user.slice/app-omasium-human.slice".to_owned(),
        memory_current_bytes: Some(1980 * MIB),
        memory_high: Some(CgroupLimit::Bytes(2048 * MIB)),
        memory_max: Some(CgroupLimit::Bytes(2560 * MIB)),
        pressure: Some(PsiMemorySample::new(26.0, 400_000, 14.0, 220_000)),
        ..CgroupMemorySample::default()
    });
    ram.source().set_sample(crit_sample);
    let (r_crit_1, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    // Critical physical/cgroup headroom (< 4%) triggers immediate Critical escalation!
    assert_eq!(r_crit_1.pressure.current_level, PressureLevel::Critical);
    assert!(r_crit_1.headroom.cgroup_constrained);
    assert_eq!(
        r_crit_1.stages_executed,
        vec![
            LadderStage::Stage1RetireHiddenSurfaces,
            LadderStage::Stage2TrimCaches,
            LadderStage::Stage3FreezeBackground,
            LadderStage::Stage4HibernateBackground,
            LadderStage::Stage5CriticalWorkerAndProfileTrim,
        ]
    );
    // Strict per-tick caps respected: <= 2 freezes, <= 1 hibernation (oldest T3Frozen bg[0]).
    assert_eq!(r_crit_1.freeze_requested.len(), 2);
    assert_eq!(r_crit_1.hibernation_requested, vec![bg[0]]);
    assert!(
        r_crit_1
            .directives
            .iter()
            .any(|d| matches!(d, RamDirective::TrimIdleAgentWorkers { .. }))
    );
    assert!(
        r_crit_1
            .directives
            .contains(&RamDirective::ReleaseIdleProfileServices {
                profile_ids: vec![idle_profile],
            })
    );
    // Main profile still has live views so it is NOT in ReleaseIdleProfileServices.
    assert!(r_crit_1.directives.iter().all(|d| match d {
        RamDirective::ReleaseIdleProfileServices { profile_ids } => {
            !profile_ids.contains(&state.default_profile_id())
        }
        _ => true,
    }));

    // Step-down requires sustained recovery + 30s dwell per tier (Critical -> High -> Elevated -> Normal).
    ram.source()
        .set_sample(MockMemorySource::sample_asahi_16gib(0.45, 0.2, 0.0));
    clock.advance(Duration::from_secs(2));
    let (r_rec_0, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_rec_0.pressure.current_level, PressureLevel::Critical);

    clock.advance(Duration::from_secs(30));
    let (r_rec_1, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_rec_1.pressure.current_level, PressureLevel::High);

    clock.advance(Duration::from_secs(2));
    let (r_rec_2a, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_rec_2a.pressure.current_level, PressureLevel::High);
    clock.advance(Duration::from_secs(30));
    let (r_rec_2b, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_rec_2b.pressure.current_level, PressureLevel::Elevated);

    clock.advance(Duration::from_secs(2));
    let _ = ram.tick_and_process(&mut state, &mut engine).unwrap();
    clock.advance(Duration::from_secs(30));
    let (r_rec_3, _) = ram.tick_and_process(&mut state, &mut engine).unwrap();
    assert_eq!(r_rec_3.pressure.current_level, PressureLevel::Normal);

    // Suspend reset clears cumulative PSI baselines cleanly.
    ram.reset_after_suspend(clock.now_monotonic());
    assert_eq!(ram.pressure_level(), PressureLevel::Normal);
    state.validate_invariants().unwrap();
}

// ---------------------------------------------------------------------------
// 4. app-omasium-agents.slice confinement & E5 DBUS_SESSION_BUS_ADDRESS strip
// ---------------------------------------------------------------------------

#[test]
fn agent_slice_confinement_always_strips_dbus_and_enforces_bounded_memory_max() {
    for (ram_mib, preset) in [
        (8 * 1024, MemoryPreset::Light),
        (16 * 1024, MemoryPreset::Balanced),
        (32 * 1024, MemoryPreset::Performance),
    ] {
        for headless in [true, false] {
            let role = ConfinementRole::AgentWorker {
                worker_id: format!("agent-{ram_mib}-{headless}"),
                headless_software: headless,
            };
            let spec = ConfinedCommandSpec::for_role(
                &role,
                ram_mib,
                preset,
                "/usr/lib/omasium/omasium-cef",
                if headless {
                    vec![
                        "--ozone-platform=headless".to_owned(),
                        "--disable-gpu".to_owned(),
                    ]
                } else {
                    vec!["--ozone-platform=wayland".to_owned()]
                },
            )
            .expect("valid agent confinement spec");

            let argv = spec.argv();
            assert_eq!(spec.program, "systemd-run");
            assert_eq!(spec.slice, AGENTS_SLICE);
            assert!(argv.iter().any(|a| a == "--user"));
            assert!(argv.iter().any(|a| a == "--scope"));
            assert!(argv.iter().any(|a| a == &format!("--slice={AGENTS_SLICE}")));
            assert!(argv.iter().any(|a| a == "MemoryAccounting=yes"));
            assert!(argv.iter().any(|a| a.starts_with("MemoryHigh=")));
            assert!(argv.iter().any(|a| a.starts_with("MemoryMax=")));
            assert!(argv.iter().any(|a| a.starts_with("TasksMax=")));
            assert!(argv.iter().any(|a| a.starts_with("CPUWeight=")));
            assert!(argv.iter().any(|a| a == "OOMPolicy=kill"));

            // Mandatory E5 escape prevention: env -u DBUS_SESSION_BUS_ADDRESS precedes target binary.
            let env_pos = argv
                .windows(3)
                .position(|w| w == ["env", "-u", STRIPPED_DBUS_ENV_VAR])
                .expect("must strip DBUS_SESSION_BUS_ADDRESS");
            let target_pos = argv
                .iter()
                .position(|a| a == "/usr/lib/omasium/omasium-cef")
                .expect("target program present");
            assert!(env_pos + 3 == target_pos);
            assert!(
                spec.unset_env_vars
                    .contains(&STRIPPED_DBUS_ENV_VAR.to_owned())
            );

            let max = spec
                .limits
                .memory_max_bytes
                .expect("bounded MemoryMax required");
            let high = spec
                .limits
                .memory_high_bytes
                .expect("bounded MemoryHigh required");
            assert!(high < max);
            assert!(max >= spec.limits.min_memory_floor_bytes);

            // Human slice also strips DBUS and receives higher CPU priority than agents.
            let human = ConfinedCommandSpec::for_role(
                &ConfinementRole::HumanHost {
                    session_id: "desktop".to_owned(),
                },
                ram_mib,
                preset,
                "/usr/lib/omasium/omasium-cef",
                vec!["--ozone-platform=wayland".to_owned()],
            )
            .expect("valid human confinement spec");
            assert_eq!(human.slice, HUMAN_SLICE);
            assert!(human.limits.cpu_weight > spec.limits.cpu_weight);
            assert!(
                human
                    .argv()
                    .windows(3)
                    .any(|w| w == ["env", "-u", STRIPPED_DBUS_ENV_VAR])
            );
        }

        // Verify aggregate slice admission control.
        let slice_budget = AgentSliceBudget::for_machine_and_preset(ram_mib, preset);
        assert_eq!(slice_budget.slice, AGENTS_SLICE);
        assert_eq!(
            slice_budget.check_admission(PressureLevel::Normal, 0, 0, 250 * MIB),
            WorkerAdmissionDecision::Admit
        );
        assert!(matches!(
            slice_budget.check_admission(PressureLevel::High, 0, 0, 250 * MIB),
            WorkerAdmissionDecision::Defer { .. }
        ));
        assert!(matches!(
            slice_budget.check_admission(
                PressureLevel::Normal,
                0,
                slice_budget.memory_max_bytes - 64 * MIB,
                250 * MIB
            ),
            WorkerAdmissionDecision::Defer { .. }
        ));
    }

    // Verify Phase 3 E5 post-launch cgroup escape detector catches Chromium's D-Bus escape.
    assert!(
        verify_single_cgroup_confinement(
            &[
                "/user.slice/user-1000.slice/app-omasium-agents.slice/omasium-agent-w1.scope"
                    .to_owned()
            ],
            "omasium-agent-w1.scope",
        )
        .is_ok()
    );
    assert!(matches!(
        verify_single_cgroup_confinement(
            &[
                "/user.slice/user-1000.slice/app.slice/app-org.chromium.Chromium-337244.scope"
                    .to_owned(),
                "/user.slice/user-1000.slice/app-omasium-agents.slice/omasium-agent-w1.scope"
                    .to_owned(),
            ],
            "omasium-agent-w1.scope",
        ),
        Err(ConfinementError::CgroupEscapeDetected { .. })
    ));
}

// ---------------------------------------------------------------------------
// 5. 50-tab sessions & 8/16/32 GiB presets vs docs/memory.md §7 targets
// ---------------------------------------------------------------------------

#[test]
fn fifty_tab_session_and_hardware_presets_meet_docs_memory_section_7_targets() {
    struct ProfileSpec {
        name: &'static str,
        ram_mib: u64,
        preset: MemoryPreset,
        arch: ArchitectureTarget,
        scale: DisplayScale,
        expected_max_live: usize,
        source_fn: fn() -> MockMemorySource,
    }

    let profiles = [
        ProfileSpec {
            name: "8 GiB constrained (Light)",
            ram_mib: 8 * 1024,
            preset: MemoryPreset::Light,
            arch: ArchitectureTarget::X86_64_4KiB,
            scale: DisplayScale::Standard1x,
            expected_max_live: 8,
            source_fn: MockMemorySource::constrained_8gib_normal,
        },
        ProfileSpec {
            name: "16 GiB Asahi ARM64 (Balanced)",
            ram_mib: 15_575,
            preset: MemoryPreset::Balanced,
            arch: ArchitectureTarget::AsahiArm64_16KiB,
            scale: DisplayScale::Retina2x,
            expected_max_live: 16,
            source_fn: MockMemorySource::asahi_16gib_normal,
        },
        ProfileSpec {
            name: "32 GiB workstation (Performance)",
            ram_mib: 32 * 1024,
            preset: MemoryPreset::Performance,
            arch: ArchitectureTarget::X86_64_4KiB,
            scale: DisplayScale::Standard1x,
            expected_max_live: 24,
            source_fn: MockMemorySource::workstation_32gib_normal,
        },
    ];

    for spec in profiles {
        assert_eq!(
            MemoryPreset::recommended_for_ram_mib(spec.ram_mib),
            spec.preset
        );

        let policy = RamPolicy::from_config(
            &MemoryConfig::default(),
            spec.preset,
            spec.ram_mib,
            &RamPolicyOverrides {
                auto_hibernate_enabled: Some(true),
                max_freezes_per_tick: Some(4),
                max_hibernations_per_tick: Some(2),
                ..RamPolicyOverrides::default()
            },
        );
        assert_eq!(policy.max_active_renderers, spec.expected_max_live);

        let (clock, mut state, mut engine, mut ram) = make_session(policy, (spec.source_fn)());
        let win = state.create_window(None).unwrap();

        // Simulate 50 visited tabs (1 active T0 + 49 visited background T2 tabs).
        let _active = state
            .open_tab(
                win,
                "https://omasium.dev/active",
                OpenTabOptions::default(),
                &mut engine,
            )
            .unwrap();
        for i in 0..49 {
            clock.advance(Duration::from_secs(1));
            open_bg_tab(
                &mut state,
                &mut engine,
                win,
                &format!("https://site-{i}.example.org/page"),
            );
        }
        state.process_engine_events(&mut engine).unwrap();
        assert_eq!(state.tabs().len(), 50);

        // Advance past freeze threshold and run bounded ticks to settle 50-tab session.
        clock.advance(Duration::from_secs(650));
        for _ in 0..30 {
            clock.advance(Duration::from_secs(5));
            let _ = ram.tick_and_process(&mut state, &mut engine).unwrap();
        }

        let status = ram.memory_status(&state);
        assert_eq!(status.tier_counts.total_tabs, 50);
        assert!(
            status.tier_counts.live_views <= spec.expected_max_live,
            "{}: live views {} exceeded max_active_renderers {}",
            spec.name,
            status.tier_counts.live_views,
            spec.expected_max_live
        );
        assert!(
            status.tier_counts.t4_hibernated >= 50 - spec.expected_max_live,
            "{}: expected oldest excess tabs hibernated to T4",
            spec.name
        );

        // All remaining hidden live tabs must have retired GPU pools (E4).
        for tab in state.tabs() {
            if !tab.tier().is_visible() {
                assert!(ram.is_surface_pool_retired(&state, tab.id));
            }
        }

        // Check modeled footprint against docs/memory.md §7.1 Visited50 ceilings
        // (using both B1 local fixture marginal 18 MiB/tab and heavy SPA 38 MiB/tab).
        let local_est =
            FootprintEstimate::from_tiers(status.tier_counts, spec.arch, spec.scale, 18.0, 0, 0);
        assert!(
            local_est.within_scenario_ceiling(RegressionScenario::Visited50),
            "{}: local 50-tab estimate {:.1} MiB exceeded §7.1 ceiling {} MiB",
            spec.name,
            local_est.estimated_pss_mib,
            RegressionScenario::Visited50.ceiling_mib(spec.arch)
        );
        assert!(
            local_est.estimated_pss_mib <= ram.policy().budget_mb as f64,
            "{}: local estimate {:.1} MiB exceeded preset budget {} MiB",
            spec.name,
            local_est.estimated_pss_mib,
            ram.policy().budget_mb
        );

        // On 16 GiB Asahi Retina 2x, verify E4 saved > 500 MiB of Vulkan GPU pool memory
        // relative to keeping all hidden live tabs allocated!
        if spec.arch == ArchitectureTarget::AsahiArm64_16KiB {
            assert!(local_est.estimated_owned_gpu_pool_mib <= 90.0);
            assert!(local_est.estimated_gpu_pool_saved_by_e4_mib > 500.0);
            // Also verify 20-visited + 2 active workers and 2 quiescent workers ceilings.
            let with_2_active = FootprintEstimate::from_tiers(
                status.tier_counts,
                spec.arch,
                spec.scale,
                18.0,
                2,
                0,
            );
            let with_2_quiescent = FootprintEstimate::from_tiers(
                status.tier_counts,
                spec.arch,
                spec.scale,
                18.0,
                0,
                2,
            );
            assert!(
                with_2_active
                    .within_scenario_ceiling(RegressionScenario::Visited20Plus2ActiveWorkers)
            );
            assert!(
                with_2_quiescent
                    .within_scenario_ceiling(RegressionScenario::Visited20Plus2QuiescentWorkers)
            );
        }

        // Verify per-profile cache & BFCache budgets emit clean E11 flags.
        let cache = ProfileCacheBudget::for_machine_and_preset(spec.ram_mib, spec.preset, false);
        let flags = cache.chromium_args();
        assert!(flags.iter().any(|f| f.contains("BackForwardCacheSize")));
        assert!(flags.iter().all(|f| !f.contains("--no-sandbox")));

        state.validate_invariants().unwrap();
    }
}

// ---------------------------------------------------------------------------
// 6. Real Linux host procfs / sysfs smoke test
// ---------------------------------------------------------------------------

#[test]
fn linux_memory_source_reads_live_host_procfs_safely() {
    let source = LinuxMemorySource::new();
    let sample = source.sample(Duration::from_secs(1));
    assert!(sample.page_size_bytes >= 4096);
    if cfg!(target_os = "linux") {
        let mem = sample.meminfo.expect("/proc/meminfo readable on Linux");
        assert!(mem.mem_total_kib > 0);
        let headroom = sample.effective_headroom();
        assert!(headroom.mem_total_bytes > 0);
        assert!((0.0..=1.0).contains(&headroom.effective_available_ratio));
    }
}

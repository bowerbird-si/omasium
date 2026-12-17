use omasium_core::{
    BrowserState, CoreError, DesktopMapping, FakeClock, OpenTabOptions, ProjectLink, TabId,
};
use omasium_engine::{DocumentId, Engine, FakeEngine, RendererExitReason};
use std::sync::Arc;

fn setup() -> (Arc<FakeClock>, BrowserState, FakeEngine) {
    let clock = Arc::new(FakeClock::default());
    let state = BrowserState::with_clock(clock.clone());
    let engine = FakeEngine::new();
    (clock, state, engine)
}

#[test]
fn main_default_named_profiles_workspaces_and_profile_preservation_on_reassignment() {
    let (_clock, mut state, mut engine) = setup();
    let main_id = state.default_profile_id();
    assert_eq!(state.profile(main_id).unwrap().name, "Main");

    // Ordinary browsing works with zero workspaces.
    let plain_win = state.create_window(None).unwrap();
    let plain_tab = state
        .open_tab(
            plain_win,
            "https://omasium.dev/welcome",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    assert_eq!(state.tab(plain_tab).unwrap().profile_id, main_id);
    assert_eq!(state.tab_profile_mismatch(plain_tab), None);

    // Create Studio profile and named workspaces with independent links.
    let studio_id = state.create_profile("Studio").unwrap();
    assert!(matches!(
        state.create_profile("studio"),
        Err(CoreError::DuplicateProfileName(_))
    ));

    let shell_ws = state
        .create_workspace(
            "shell",
            None, // inherits Main
            Some(ProjectLink {
                git_repo: Some("~/Projects/shell".into()),
                t3_project: None,
                dev_machine: Some("mbp".into()),
            }),
            Some(DesktopMapping {
                display: Some("laptop".into()),
                slot: Some(2),
            }),
        )
        .unwrap();
    let ginger_ws = state
        .create_workspace(
            "ginger",
            Some(studio_id),
            Some(ProjectLink {
                git_repo: None,
                t3_project: Some("ginger".into()),
                dev_machine: None,
            }),
            None,
        )
        .unwrap();

    assert_eq!(
        state.effective_workspace_profile(shell_ws).unwrap(),
        main_id
    );
    assert_eq!(
        state.effective_workspace_profile(ginger_ws).unwrap(),
        studio_id
    );

    let ginger_win = state.create_window(Some(ginger_ws)).unwrap();
    let existing_tab = state
        .open_tab(
            ginger_win,
            "https://linear.app/ginger",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    assert_eq!(state.tab(existing_tab).unwrap().profile_id, studio_id);
    assert_eq!(state.tab_profile_mismatch(existing_tab), None);

    // Reassign ginger from Studio -> Main:
    // Existing open tab MUST preserve Studio; only new tabs inherit Main!
    state
        .assign_workspace_profile(ginger_ws, Some(main_id))
        .unwrap();
    assert_eq!(state.tab(existing_tab).unwrap().profile_id, studio_id);
    assert_eq!(
        state.tab_profile_mismatch(existing_tab),
        Some((studio_id, main_id))
    );

    let new_tab = state
        .open_tab(
            ginger_win,
            "https://github.com/pulls",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    assert_eq!(state.tab(new_tab).unwrap().profile_id, main_id);
    assert_eq!(state.tab_profile_mismatch(new_tab), None);

    // Profile deletion protection: Main cannot be deleted; Studio cannot be deleted while in use.
    assert_eq!(
        state.delete_profile(main_id),
        Err(CoreError::CannotDeleteDefaultProfile)
    );
    assert_eq!(
        state.delete_profile(studio_id),
        Err(CoreError::ProfileInUse {
            profile_id: studio_id,
            tab_count: 1,
        })
    );
    state.close_tab(existing_tab, &mut engine).unwrap();
    state.delete_profile(studio_id).unwrap();
    assert!(state.profile(studio_id).is_none());
    state.validate_invariants().unwrap();
}

#[test]
fn stable_ids_decoupled_from_visible_indices_mru_cycle_and_opener_focus_return() {
    let (_clock, mut state, mut engine) = setup();
    let win = state.create_window(None).unwrap();

    let tab_a = state
        .open_tab(
            win,
            "https://example.com/a",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let tab_b = state
        .open_tab(
            win,
            "https://example.com/b",
            OpenTabOptions {
                opener_tab_id: Some(tab_a),
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let tab_c = state
        .open_tab(
            win,
            "https://example.com/c",
            OpenTabOptions {
                opener_tab_id: Some(tab_a),
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();

    // Reordering changes visible indices without changing stable ULID TabIds.
    assert_eq!(state.window(win).unwrap().tab_index(tab_c), Some(2));
    state.reorder_tab(win, tab_c, 0).unwrap();
    assert_eq!(state.window(win).unwrap().tabs, vec![tab_c, tab_a, tab_b]);
    assert_eq!(state.window(win).unwrap().tab_index(tab_c), Some(0));

    // MRU order: C (focused), B, A.
    assert_eq!(
        state.window(win).unwrap().mru_tabs,
        vec![tab_c, tab_b, tab_a]
    );

    // Ctrl+Tab cycle freezes MRU order across steps until release/commit!
    let first_pick = state.begin_mru_cycle(win).unwrap();
    assert_eq!(first_pick, Some(tab_b));
    assert_eq!(
        state.window(win).unwrap().mru_tabs,
        vec![tab_c, tab_b, tab_a]
    );
    let second_pick = state.step_mru_cycle(win, true).unwrap();
    assert_eq!(second_pick, Some(tab_a));
    // Stepping backward returns to B without mutating mru_tabs yet.
    let back_pick = state.step_mru_cycle(win, false).unwrap();
    assert_eq!(back_pick, Some(tab_b));
    assert_eq!(
        state.window(win).unwrap().mru_tabs,
        vec![tab_c, tab_b, tab_a]
    );

    // Commit activates B and updates MRU order to [B, C, A].
    assert_eq!(
        state.commit_mru_cycle(win, &mut engine).unwrap(),
        Some(tab_b)
    );
    assert_eq!(state.window(win).unwrap().focused_tab(), Some(tab_b));
    assert_eq!(
        state.window(win).unwrap().mru_tabs,
        vec![tab_b, tab_c, tab_a]
    );

    // Closing B (opened by A) returns focus smartly to parent A, even though C is next in MRU!
    let next = state.close_tab(tab_b, &mut engine).unwrap();
    assert_eq!(next, Some(tab_a));
    assert_eq!(state.window(win).unwrap().focused_tab(), Some(tab_a));

    // Open two more children from A; protect one with ActiveDraft; close_child_tabs skips protected.
    let child_plain = state
        .open_tab(
            win,
            "https://example.com/child1",
            OpenTabOptions {
                opener_tab_id: Some(tab_a),
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let child_draft = state
        .open_tab(
            win,
            "https://example.com/child2",
            OpenTabOptions {
                opener_tab_id: Some(tab_a),
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    state
        .set_tab_active_draft(child_draft, true, Some(&mut engine))
        .unwrap();
    let closed_children = state.close_child_tabs(tab_a, &mut engine).unwrap();
    assert!(closed_children.contains(&child_plain));
    assert!(closed_children.contains(&tab_c));
    assert!(!closed_children.contains(&child_draft));
    assert!(state.tab(child_draft).is_some());

    // ID serialization roundtrip sanity.
    let json = serde_json::to_string(&tab_a).unwrap();
    let parsed: TabId = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, tab_a);
    state.validate_invariants().unwrap();
}

#[test]
fn stale_document_navigation_and_closed_tab_events_are_rejected() {
    let (_clock, mut state, mut engine) = setup();
    let win = state.create_window(None).unwrap();
    let tab = state
        .open_tab(
            win,
            "https://omasium.dev/v1",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let report1 = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(report1.applied_commits.len(), 1);
    let doc1 = state.tab(tab).unwrap().current_document_id.unwrap();
    let view = state.tab(tab).unwrap().view_id.unwrap();

    // Navigate to same URL -> fresh DocumentId > doc1 is accepted.
    state
        .navigate_tab(tab, "https://omasium.dev/v1", &mut engine)
        .unwrap();
    let report2 = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(report2.applied_commits.len(), 1);
    let doc2 = state.tab(tab).unwrap().current_document_id.unwrap();
    assert!(doc2 > doc1);

    // Inject a stale out-of-order navigation commit with doc1 (and equal doc2) -> MUST be rejected!
    engine.inject_stale_navigation_commit(view, doc1, "https://evil.example/stale", "Stale");
    engine.inject_stale_navigation_commit(view, doc2, "https://evil.example/dup", "Duplicate");
    let stale_report = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(stale_report.applied_commits.len(), 0);
    assert_eq!(stale_report.ignored_stale_events, 2);
    assert_eq!(
        state.tab(tab).unwrap().current_url,
        "https://omasium.dev/v1"
    );
    assert_eq!(state.tab(tab).unwrap().current_document_id, Some(doc2));

    // Renderer crash clears document; reload recovers cleanly.
    engine
        .inject_renderer_exit(view, RendererExitReason::Crashed)
        .unwrap();
    let crash_report = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(crash_report.crashed_tabs, vec![tab]);
    assert!(state.tab(tab).unwrap().crashed);
    assert_eq!(state.tab(tab).unwrap().current_document_id, None);

    state.reload_tab(tab, &mut engine).unwrap();
    let rec_report = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(rec_report.applied_commits.len(), 1);
    assert!(!state.tab(tab).unwrap().crashed);
    assert!(state.tab(tab).unwrap().current_document_id.unwrap() > doc2);

    // Close tab, then deliver a delayed commit for its closed ViewId -> ignored cleanly.
    state.close_tab(tab, &mut engine).unwrap();
    let _ = engine.drain_events();
    engine.inject_stale_navigation_commit(
        view,
        DocumentId::new(999),
        "https://omasium.dev/late",
        "Late",
    );
    let late_report = state.process_engine_events(&mut engine).unwrap();
    assert_eq!(late_report.applied_commits.len(), 0);
    assert_eq!(late_report.ignored_stale_events, 1);
    state.validate_invariants().unwrap();
}

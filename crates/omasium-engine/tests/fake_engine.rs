use omasium_engine::{
    BeforeUnloadDecision, CloseMode, ContextKind, ContextSpec, CreateViewSpec, DocumentId, Engine,
    EngineCapabilities, EngineError, EngineEvent, FakeEngine, InputEvent, NavigationCommitMode,
    NavigationKind, ProfileId, RecordedCommand, RendererExitReason, ScriptedNavigation,
    TabLifecycleOp, Ulid, UlidError, UlidGenerator, ViewportGeometry, WebLifecycleState,
};
use std::str::FromStr;

fn test_profile(seed: u64) -> ProfileId {
    let mut ulids = UlidGenerator::with_seed(seed);
    ProfileId::from_ulid(ulids.generate(1_797_465_600_000))
}

#[test]
fn ulid_encoding_decoding_ordering_and_monotonicity() {
    let mut ulids = UlidGenerator::with_seed(42);
    let u1 = ulids.generate(1_797_465_600_000);
    let u2 = ulids.generate(1_797_465_600_000);
    let u3 = ulids.generate(1_797_465_599_000); // backward clock skew stays strictly monotonic
    let u4 = ulids.generate(1_797_465_601_000);

    assert!(u1 < u2);
    assert!(u2 < u3);
    assert!(u3 < u4);
    assert!(u1.to_string() < u2.to_string());
    assert!(u2.to_string() < u3.to_string());
    assert!(u3.to_string() < u4.to_string());

    for u in [u1, u2, u3, u4] {
        let encoded = u.to_string();
        assert_eq!(encoded.len(), 26);
        let decoded = Ulid::from_str(&encoded).unwrap();
        assert_eq!(decoded, u);

        let json = serde_json::to_string(&u).unwrap();
        let roundtrip: Ulid = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, u);
    }

    // Crockford aliases (i/I/l/L -> 1, o/O -> 0) and lowercase support.
    let aliased = Ulid::from_str("0o0o0o0o0o0o0o0o0o0o0iIlL1").unwrap();
    let canonical = Ulid::from_str("00000000000000000000011111").unwrap();
    assert_eq!(aliased, canonical);

    assert_eq!(Ulid::from_str("short"), Err(UlidError::InvalidLength(5)));
    assert_eq!(
        Ulid::from_str("80000000000000000000000000"),
        Err(UlidError::Overflow)
    );
    assert!(matches!(
        Ulid::from_str("0000000000000000000000000U"),
        Err(UlidError::InvalidCharacter { index: 25, ch: 'U' })
    ));
}

#[test]
fn every_navigation_including_same_url_and_reload_mints_fresh_document_id() {
    let mut engine = FakeEngine::new();
    let ctx = engine
        .create_context(ContextSpec {
            profile_id: test_profile(1),
            kind: ContextKind::Persistent {
                storage_key: "main".into(),
            },
        })
        .unwrap();
    let view = engine
        .create_view(CreateViewSpec {
            context_id: ctx,
            initial_url: Some("https://example.com/a".into()),
            geometry: ViewportGeometry::default(),
            initially_hidden: false,
        })
        .unwrap();
    let events1 = engine.drain_events();
    let doc1 = events1
        .iter()
        .find_map(|e| match e {
            EngineEvent::NavigationCommitted(c) => Some(c.document_id),
            _ => None,
        })
        .expect("initial commit");

    // Navigate to the EXACT SAME URL -> must still mint a strictly newer DocumentId.
    engine.navigate(view, "https://example.com/a").unwrap();
    let events2 = engine.drain_events();
    let commit2 = events2
        .iter()
        .find_map(|e| match e {
            EngineEvent::NavigationCommitted(c) => Some(c.clone()),
            _ => None,
        })
        .expect("same-url commit");
    assert_eq!(commit2.kind, NavigationKind::SameUrl);
    assert!(commit2.document_id > doc1);

    // Reload -> also mints a strictly newer DocumentId.
    engine.reload(view).unwrap();
    let events3 = engine.drain_events();
    let commit3 = events3
        .iter()
        .find_map(|e| match e {
            EngineEvent::NavigationCommitted(c) => Some(c.clone()),
            _ => None,
        })
        .expect("reload commit");
    assert_eq!(commit3.kind, NavigationKind::Reload);
    assert!(commit3.document_id > commit2.document_id);

    // Input targeting superseded DocumentId is strictly rejected.
    let stale_err = engine
        .send_input(
            view,
            doc1,
            InputEvent::KeyPress {
                key: "Enter".into(),
            },
        )
        .unwrap_err();
    assert_eq!(
        stale_err,
        EngineError::StaleDocument {
            view_id: view,
            expected: doc1,
            actual: Some(commit3.document_id),
        }
    );

    // Input targeting current DocumentId succeeds and is recorded.
    engine
        .send_input(
            view,
            commit3.document_id,
            InputEvent::TextInsert {
                text: "hello".into(),
            },
        )
        .unwrap();
    assert!(engine.recorded_commands().iter().any(|cmd| matches!(
        cmd,
        RecordedCommand::SendInput { document_id, .. } if *document_id == commit3.document_id
    )));
}

#[test]
fn scripted_navigations_defer_fail_redirect_and_history_traversal() {
    let mut engine = FakeEngine::new().with_commit_mode(NavigationCommitMode::Immediate);
    let ctx = engine
        .create_context(ContextSpec {
            profile_id: test_profile(2),
            kind: ContextKind::Persistent {
                storage_key: "main".into(),
            },
        })
        .unwrap();
    let view = engine
        .create_view(CreateViewSpec {
            context_id: ctx,
            initial_url: Some("https://omasium.dev/start".into()),
            geometry: ViewportGeometry::default(),
            initially_hidden: false,
        })
        .unwrap();
    let _ = engine.drain_events();

    // Scripted redirect + POST data.
    engine
        .script_next_navigation(
            view,
            ScriptedNavigation::Commit {
                final_url: Some("https://omasium.dev/submitted".into()),
                title: "Submitted".into(),
                has_post_data: true,
                http_status: Some(303),
            },
        )
        .unwrap();
    engine.navigate(view, "https://omasium.dev/form").unwrap();
    let evs = engine.drain_events();
    let commit = evs
        .iter()
        .find_map(|e| match e {
            EngineEvent::NavigationCommitted(c) => Some(c.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(commit.url, "https://omasium.dev/submitted");
    assert_eq!(commit.kind, NavigationKind::Redirect);
    assert!(commit.has_post_data);
    assert!(commit.can_go_back);
    assert!(!commit.can_go_forward);

    // Scripted navigation failure leaves current document intact.
    engine
        .script_next_navigation(
            view,
            ScriptedNavigation::Fail {
                error_code: -105,
                reason: "ERR_NAME_NOT_RESOLVED".into(),
            },
        )
        .unwrap();
    engine
        .navigate(view, "https://nonexistent.invalid/")
        .unwrap();
    let fail_evs = engine.drain_events();
    assert!(fail_evs.iter().any(|e| matches!(
        e,
        EngineEvent::NavigationFailed {
            error_code: -105,
            ..
        }
    )));
    assert_eq!(
        engine.view_snapshot(view).unwrap().current_document_id,
        Some(commit.document_id)
    );

    // Scripted deferred navigation stays loading until manually committed.
    engine
        .script_next_navigation(
            view,
            ScriptedNavigation::Defer {
                title: "Deferred Page".into(),
                has_post_data: false,
                http_status: Some(200),
            },
        )
        .unwrap();
    engine.navigate(view, "https://omasium.dev/slow").unwrap();
    assert!(engine.view_snapshot(view).unwrap().is_loading);
    let committed_slow = engine.commit_pending_navigation(view).unwrap();
    assert_eq!(committed_slow.title, "Deferred Page");
    assert!(!engine.view_snapshot(view).unwrap().is_loading);

    // Back / Forward traversal produces new DocumentIds.
    engine.go_back(view).unwrap();
    let snap_back = engine.view_snapshot(view).unwrap();
    assert_eq!(
        snap_back.current_url.as_deref(),
        Some("https://omasium.dev/submitted")
    );
    assert!(snap_back.current_document_id.unwrap() > committed_slow.document_id);

    engine.go_forward(view).unwrap();
    let snap_fwd = engine.view_snapshot(view).unwrap();
    assert_eq!(
        snap_fwd.current_url.as_deref(),
        Some("https://omasium.dev/slow")
    );
    assert!(snap_fwd.current_document_id.unwrap() > snap_back.current_document_id.unwrap());
}

#[test]
fn freeze_thaw_revision_checks_and_cooperative_close_beforeunload() {
    let mut engine = FakeEngine::new();
    let ctx = engine
        .create_context(ContextSpec {
            profile_id: test_profile(3),
            kind: ContextKind::Persistent {
                storage_key: "main".into(),
            },
        })
        .unwrap();
    let view = engine
        .create_view(CreateViewSpec {
            context_id: ctx,
            initial_url: Some("https://omasium.dev/draft".into()),
            geometry: ViewportGeometry::default(),
            initially_hidden: false,
        })
        .unwrap();
    let _ = engine.drain_events();

    // Freezing a visible view must fail.
    let err = engine
        .apply_lifecycle_op(
            view,
            TabLifecycleOp::SetWebLifecycleState {
                state: WebLifecycleState::Frozen,
                expected_revision: 1,
            },
        )
        .unwrap_err();
    assert!(matches!(
        err,
        EngineError::InvalidLifecycleTransition { .. }
    ));

    // Hide, then freeze with matching revision -> succeeds.
    engine
        .apply_lifecycle_op(view, TabLifecycleOp::Hide)
        .unwrap();
    engine
        .apply_lifecycle_op(
            view,
            TabLifecycleOp::SetWebLifecycleState {
                state: WebLifecycleState::Frozen,
                expected_revision: 1,
            },
        )
        .unwrap();
    assert_eq!(
        engine.view_snapshot(view).unwrap().lifecycle_state,
        WebLifecycleState::Frozen
    );

    // Stale revision rejected cleanly.
    let rev2 = engine.bump_activity_revision(view).unwrap();
    assert_eq!(rev2, 2);
    let stale = engine
        .apply_lifecycle_op(
            view,
            TabLifecycleOp::SetWebLifecycleState {
                state: WebLifecycleState::Active,
                expected_revision: 1,
            },
        )
        .unwrap_err();
    assert_eq!(
        stale,
        EngineError::StaleActivityRevision {
            view_id: view,
            command_revision: 1,
            current_revision: 2,
        }
    );

    // Thaw while hidden with matching revision.
    engine
        .apply_lifecycle_op(
            view,
            TabLifecycleOp::SetWebLifecycleState {
                state: WebLifecycleState::Active,
                expected_revision: rev2,
            },
        )
        .unwrap();
    assert_eq!(
        engine.view_snapshot(view).unwrap().lifecycle_state,
        WebLifecycleState::Active
    );
    let _ = engine.drain_events();

    // Arm beforeunload -> cooperative close requests prompt and can be cancelled.
    engine.set_before_unload_handler(view, true).unwrap();
    engine
        .apply_lifecycle_op(
            view,
            TabLifecycleOp::Close {
                mode: CloseMode::Cooperative,
                expected_revision: rev2,
            },
        )
        .unwrap();
    assert!(engine.view_snapshot(view).unwrap().awaiting_before_unload);
    assert!(!engine.view_snapshot(view).unwrap().closed);

    engine
        .respond_before_unload(view, BeforeUnloadDecision::CancelAndProtect)
        .unwrap();
    let evs = engine.drain_events();
    assert!(evs.iter().any(
        |e| matches!(e, EngineEvent::BeforeUnloadCancelled { view_id, .. } if *view_id == view)
    ));
    assert_eq!(engine.live_view_count(), 1);

    // Context cannot be destroyed while a view is live.
    assert_eq!(
        engine.destroy_context(ctx),
        Err(EngineError::ContextHasActiveViews {
            context_id: ctx,
            active_views: 1,
        })
    );

    // Proceeding on beforeunload closes the view cleanly and frees the context.
    engine
        .apply_lifecycle_op(
            view,
            TabLifecycleOp::Close {
                mode: CloseMode::Cooperative,
                expected_revision: rev2,
            },
        )
        .unwrap();
    engine
        .respond_before_unload(view, BeforeUnloadDecision::Proceed)
        .unwrap();
    assert_eq!(engine.live_view_count(), 0);
    engine.destroy_context(ctx).unwrap();
    assert_eq!(engine.context_count(), 0);
}

#[test]
fn renderer_exit_host_crash_and_capability_gating() {
    let mut engine = FakeEngine::new().with_capabilities(EngineCapabilities {
        supports_web_lifecycle_freeze: false,
        ..EngineCapabilities::default()
    });
    let ctx = engine
        .create_context(ContextSpec {
            profile_id: test_profile(4),
            kind: ContextKind::Private,
        })
        .unwrap();
    let view = engine
        .create_view(CreateViewSpec {
            context_id: ctx,
            initial_url: Some("https://omasium.dev/crash".into()),
            geometry: ViewportGeometry::default(),
            initially_hidden: true,
        })
        .unwrap();
    let _ = engine.drain_events();

    // Disabled freeze capability reports Unsupported.
    let err = engine
        .apply_lifecycle_op(
            view,
            TabLifecycleOp::SetWebLifecycleState {
                state: WebLifecycleState::Frozen,
                expected_revision: 1,
            },
        )
        .unwrap_err();
    assert!(matches!(err, EngineError::Unsupported(_)));

    // Renderer exit clears current document; reload recovers with fresh DocumentId.
    let before_doc = engine
        .view_snapshot(view)
        .unwrap()
        .current_document_id
        .unwrap();
    engine
        .inject_renderer_exit(view, RendererExitReason::Crashed)
        .unwrap();
    assert!(engine.view_snapshot(view).unwrap().crashed);
    assert_eq!(
        engine.view_snapshot(view).unwrap().current_document_id,
        None
    );
    let _ = engine.drain_events();

    engine.reload(view).unwrap();
    let recovered = engine.view_snapshot(view).unwrap();
    assert!(!recovered.crashed);
    assert!(recovered.current_document_id.unwrap() > before_doc);

    // Host crash closes all live views and increments incarnation.
    assert_eq!(engine.host_incarnation(), 1);
    let affected = engine.inject_host_crash();
    assert_eq!(affected, vec![view]);
    assert_eq!(engine.host_incarnation(), 2);
    assert_eq!(engine.live_view_count(), 0);

    // Recorded command inspection works end-to-end.
    assert!(!engine.recorded_commands().is_empty());
    engine.clear_recorded_commands();
    assert!(engine.recorded_commands().is_empty());

    // Sanity check DocumentId Display / serialization.
    assert_eq!(DocumentId::new(7).to_string(), "doc_7");
}

use omasium_core::{
    BrowserState, CleanupMode, ColdFolderRestoreSpec, ColdPinSpec, CoreError, FakeClock,
    FolderKind, MAX_FOLDER_DEPTH, OpenTabOptions, OrgOp, OrgScope, ProtectionReason, RailEntry,
    TabLifecycleTier,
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
fn pins_track_independent_home_url_current_url_and_reset() {
    let (_clock, mut state, mut engine) = setup();
    let win = state.create_window(None).unwrap();
    let tab = state
        .open_tab(
            win,
            "https://github.com/pulls/review-requested",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    let pin_id = state.pin_tab(tab, None).unwrap();
    assert_eq!(
        state.pin(pin_id).unwrap().home_url,
        "https://github.com/pulls/review-requested"
    );
    assert!(!state.pin(pin_id).unwrap().has_drifted());

    // Navigating updates current_url while preserving home_url.
    state
        .navigate_tab(
            tab,
            "https://github.com/omacom/omasium/pull/482",
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();
    assert_eq!(
        state.pin(pin_id).unwrap().home_url,
        "https://github.com/pulls/review-requested"
    );
    assert_eq!(
        state.pin(pin_id).unwrap().current_url,
        "https://github.com/omacom/omasium/pull/482"
    );
    assert!(state.pin(pin_id).unwrap().has_drifted());

    // Resetting pin navigates back to home_url.
    let doc_before_reset = state.tab(tab).unwrap().current_document_id.unwrap();
    state.reset_pin(pin_id, Some(&mut engine)).unwrap();
    state.process_engine_events(&mut engine).unwrap();
    assert_eq!(
        state.pin(pin_id).unwrap().current_url,
        "https://github.com/pulls/review-requested"
    );
    assert_eq!(
        state.tab(tab).unwrap().current_url,
        "https://github.com/pulls/review-requested"
    );
    assert!(state.tab(tab).unwrap().current_document_id.unwrap() > doc_before_reset);
    state.validate_invariants().unwrap();
}

#[test]
fn pinned_folders_enforce_depth_cap_collapse_and_cold_metadata_restore() {
    let (_clock, mut state, mut engine) = setup();
    let main_id = state.default_profile_id();
    let studio_id = state.create_profile("Studio").unwrap();
    let ws = state.create_workspace("shell", None, None, None).unwrap();
    let win = state.create_window(Some(ws)).unwrap();
    let scope = OrgScope::Workspace(ws);

    // Depth 1 & Depth 2 succeed; Depth 3 is strictly rejected!
    let root = state
        .create_folder(scope, None, "Infra", FolderKind::Pinned, false)
        .unwrap();
    assert_eq!(state.folder_depth(root), Some(1));

    let sub = state
        .create_folder(scope, Some(root), "Staging", FolderKind::Pinned, false)
        .unwrap();
    assert_eq!(state.folder_depth(sub), Some(2));

    assert_eq!(
        state.create_folder(scope, Some(sub), "TooDeep", FolderKind::Pinned, false),
        Err(CoreError::FolderDepthExceeded {
            max_depth: MAX_FOLDER_DEPTH,
        })
    );

    // Moving a depth-1 folder that already has a child under another depth-1 folder
    // would produce depth 3 -> must be rejected!
    let other_root = state
        .create_folder(scope, None, "Docs", FolderKind::Pinned, false)
        .unwrap();
    assert_eq!(
        state.move_folder(root, Some(other_root)),
        Err(CoreError::FolderDepthExceeded {
            max_depth: MAX_FOLDER_DEPTH,
        })
    );
    // Moving a folder into itself or its own descendant -> cycle error!
    assert_eq!(
        state.move_folder(root, Some(root)),
        Err(CoreError::FolderCycle {
            folder_id: root,
            target_parent_id: root,
        })
    );
    assert_eq!(
        state.move_folder(root, Some(sub)),
        Err(CoreError::FolderCycle {
            folder_id: root,
            target_parent_id: sub,
        })
    );

    // Cold metadata restore creates folders + pins with ZERO live engine views!
    let cold_spec = ColdFolderRestoreSpec {
        title: "Services".into(),
        kind: FolderKind::Pinned,
        collapsed: true,
        pins: vec![ColdPinSpec {
            title: "Grafana".into(),
            home_url: "https://grafana.internal/".into(),
            current_url: Some("https://grafana.internal/d/cpu".into()),
            profile_id: studio_id,
        }],
        child_folders: vec![ColdFolderRestoreSpec {
            title: "Logs".into(),
            kind: FolderKind::Pinned,
            collapsed: true,
            pins: vec![ColdPinSpec {
                title: "Loki".into(),
                home_url: "https://loki.internal/".into(),
                current_url: None,
                profile_id: main_id,
            }],
            child_folders: Vec::new(),
        }],
    };
    let restored = state.restore_cold_folder(scope, &cold_spec).unwrap();
    assert_eq!(restored.all_folder_ids.len(), 2);
    assert_eq!(restored.created_pin_ids.len(), 2);
    assert_eq!(engine.live_view_count(), 0);
    for &pid in &restored.created_pin_ids {
        assert!(state.pin(pid).unwrap().is_cold());
    }

    // Invalid depth-3 cold restore is rejected atomically (creates zero folders/pins).
    let bad_spec = ColdFolderRestoreSpec {
        title: "L1".into(),
        kind: FolderKind::Pinned,
        collapsed: true,
        pins: vec![],
        child_folders: vec![ColdFolderRestoreSpec {
            title: "L2".into(),
            kind: FolderKind::Pinned,
            collapsed: true,
            pins: vec![],
            child_folders: vec![ColdFolderRestoreSpec {
                title: "L3".into(),
                kind: FolderKind::Pinned,
                collapsed: true,
                pins: vec![],
                child_folders: vec![],
            }],
        }],
    };
    assert_eq!(
        state.restore_cold_folder(scope, &bad_spec),
        Err(CoreError::FolderDepthExceeded {
            max_depth: MAX_FOLDER_DEPTH,
        })
    );

    // Activating a cold pin wakes it in its bound Studio profile; collapsed folder
    // still shows `contains_active == true` without shifting top-level rail entries!
    let grafana_pin = restored.created_pin_ids[0];
    let grafana_tab = state.activate_pin(grafana_pin, win, &mut engine).unwrap();
    assert_eq!(state.tab(grafana_tab).unwrap().profile_id, studio_id);
    assert_eq!(engine.live_view_count(), 1);
    assert!(state.folder_contains_active_tab(win, restored.root_folder_id));

    let rail_collapsed = state.visible_rail_entries(win).unwrap();
    assert!(rail_collapsed.iter().any(|e| matches!(
        e,
        RailEntry::Folder {
            folder_id,
            collapsed: true,
            contains_active: true,
            item_count: 2,
        } if *folder_id == restored.root_folder_id
    )));

    // Expand/collapse toggle works cleanly.
    assert!(!state.toggle_folder(restored.root_folder_id).unwrap());
    assert!(state.toggle_folder(restored.root_folder_id).unwrap());

    // Resetting folder pins resets both depth-1 and depth-2 drifted pins.
    let reset_ids = state
        .reset_folder_pins(restored.root_folder_id, Some(&mut engine))
        .unwrap();
    assert_eq!(reset_ids.len(), 2);
    assert_eq!(
        state.pin(grafana_pin).unwrap().current_url,
        "https://grafana.internal/"
    );
    state.validate_invariants().unwrap();
}

#[test]
fn global_pins_are_bounded_and_preserve_bound_profile_across_workspaces() {
    let (_clock, mut state, mut engine) = setup();
    let main_id = state.default_profile_id();
    let studio_id = state.create_profile("Studio").unwrap();
    let ws_main = state.create_workspace("Reading", None, None, None).unwrap();
    let ws_studio = state
        .create_workspace("ginger", Some(studio_id), None, None)
        .unwrap();
    let win_main = state.create_window(Some(ws_main)).unwrap();
    let win_studio = state.create_window(Some(ws_studio)).unwrap();

    // Fill up to default bound (6); 7th must fail.
    let linear = state
        .add_global_pin("Linear", "https://linear.app/ginger", Some(studio_id))
        .unwrap();
    let mail = state
        .add_global_pin("Mail", "https://mail.example.com/", None) // defaults to Main
        .unwrap();
    for i in 0..4 {
        state
            .add_global_pin(
                format!("App {i}"),
                format!("https://app{i}.example.com/"),
                None,
            )
            .unwrap();
    }
    assert_eq!(state.global_pins().len(), 6);
    assert_eq!(
        state.add_global_pin("Overflow", "https://overflow.example.com/", None),
        Err(CoreError::GlobalPinLimitReached { max: 6 })
    );

    // Opening Studio-bound Global Pin from a Main workspace window keeps Studio profile!
    let linear_tab = state
        .activate_global_pin(linear, win_main, &mut engine)
        .unwrap();
    assert_eq!(state.tab(linear_tab).unwrap().profile_id, studio_id);

    // Opening Main-bound Global Pin from a Studio workspace window keeps Main profile!
    let mail_tab = state
        .activate_global_pin(mail, win_studio, &mut engine)
        .unwrap();
    assert_eq!(state.tab(mail_tab).unwrap().profile_id, main_id);

    // Reorder & remove work cleanly.
    state.reorder_global_pin(mail, 0).unwrap();
    assert_eq!(state.global_pins()[0].id, mail);
    state.remove_global_pin(mail).unwrap();
    assert_eq!(state.global_pins().len(), 5);
    state.validate_invariants().unwrap();
}

#[test]
fn quick_stash_and_atomic_organization_batch_undo() {
    let (_clock, mut state, mut engine) = setup();
    // Cleanup is strictly off by default.
    assert_eq!(state.cleanup_policy().mode, CleanupMode::Off);

    let win1 = state.create_window(None).unwrap();
    let win2 = state.create_window(None).unwrap();
    let w2_tab = state
        .open_tab(
            win2,
            "https://other.example/keep",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    state.focus_window(win1, &mut engine).unwrap();

    let tab_active = state
        .open_tab(
            win1,
            "https://omasium.dev/active",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let tab_stash_1 = state
        .open_tab(
            win1,
            "https://omasium.dev/doc-1",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let tab_draft = state
        .open_tab(
            win1,
            "https://omasium.dev/draft",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let tab_stash_2 = state
        .open_tab(
            win1,
            "https://omasium.dev/doc-2",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let tab_pinned = state
        .open_tab(
            win1,
            "https://omasium.dev/pinned",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    state
        .set_tab_active_draft(tab_draft, true, Some(&mut engine))
        .unwrap();
    let _pin = state.pin_tab(tab_pinned, None).unwrap();

    let live_before = engine.live_view_count();
    let order_before = state.window(win1).unwrap().tabs.clone();
    assert_eq!(
        order_before,
        vec![tab_active, tab_stash_1, tab_draft, tab_stash_2, tab_pinned]
    );

    // Quick Stash sweeps ONLY eligible ordinary tabs (doc-1, doc-2), closes their views,
    // and strictly preserves active, draft, and pinned tabs.
    let stash = state
        .quick_stash(win1, Some("Stashed · 17 Dec".into()), Some(&mut engine))
        .unwrap();
    assert_eq!(stash.stashed_tabs, vec![tab_stash_1, tab_stash_2]);
    assert_eq!(engine.live_view_count(), live_before - 2);
    assert!(state.folder(stash.folder_id).unwrap().collapsed);
    assert_eq!(
        state.folder(stash.folder_id).unwrap().kind,
        FolderKind::Stashed
    );
    assert_eq!(state.folder(stash.folder_id).unwrap().pins.len(), 2);
    assert!(stash.skipped_protected.iter().any(|(id, reasons)| {
        *id == tab_draft && reasons.contains(&ProtectionReason::ActiveDraft)
    }));
    assert!(stash.skipped_protected.iter().any(|(id, reasons)| {
        *id == tab_active && reasons.contains(&ProtectionReason::Visible)
    }));
    assert!(stash.skipped_protected.iter().any(|(id, reasons)| {
        *id == tab_pinned && reasons.contains(&ProtectionReason::PinnedProtected)
    }));

    // Navigate Window 2 before undoing Window 1's stash -> undo must NOT clobber Window 2!
    state
        .navigate_tab(w2_tab, "https://other.example/updated", &mut engine)
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    // Atomic Undo restores exact TabIds and original order in Window 1 and removes stash folder.
    let undone_batch = state.undo_last_organization().unwrap();
    assert_eq!(undone_batch, stash.batch_id);
    assert!(state.folder(stash.folder_id).is_none());
    assert_eq!(state.window(win1).unwrap().tabs, order_before);
    assert_eq!(
        state.tab(tab_stash_1).unwrap().tier(),
        TabLifecycleTier::T5Cold
    );
    assert_eq!(
        state.tab(w2_tab).unwrap().current_url,
        "https://other.example/updated"
    );

    // Private window cannot Quick Stash.
    let priv_win = state.create_private_window().unwrap();
    assert_eq!(
        state.quick_stash(priv_win, None, Some(&mut engine)),
        Err(CoreError::PrivateWindowCannotStash(priv_win))
    );

    // Atomic batch dry-run + failure rollback + multi-op undo.
    let scope = OrgScope::Window(win1);
    let f1 = state
        .create_folder(scope, None, "Root", FolderKind::Pinned, false)
        .unwrap();
    let f2 = state
        .create_folder(scope, Some(f1), "Child", FolderKind::Pinned, false)
        .unwrap();

    // Batch where op #2 fails (depth 3): op #1 MUST be completely rolled back!
    let failing_ops = vec![
        OrgOp::RenameFolder {
            folder_id: f1,
            new_title: "ShouldRollback".into(),
        },
        OrgOp::CreateFolder {
            scope,
            parent_folder_id: Some(f2),
            title: "IllegalDepth3".into(),
            kind: FolderKind::Pinned,
            collapsed: false,
        },
    ];
    assert_eq!(
        state.apply_organization_batch("bad", &failing_ops, false, Some(&mut engine)),
        Err(CoreError::FolderDepthExceeded {
            max_depth: MAX_FOLDER_DEPTH,
        })
    );
    assert_eq!(state.folder(f1).unwrap().title, "Root");

    // Dry-run succeeds without mutating live state.
    let good_ops = vec![
        OrgOp::RenameFolder {
            folder_id: f1,
            new_title: "RenamedRoot".into(),
        },
        OrgOp::ToggleFolder {
            folder_id: f1,
            collapsed: true,
        },
        OrgOp::ReorderTab {
            window_id: win1,
            tab_id: tab_stash_1,
            new_index: 4,
        },
    ];
    let dry = state
        .apply_organization_batch("preview", &good_ops, true, None)
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.batch_id, None);
    assert_eq!(state.folder(f1).unwrap().title, "Root");
    assert!(!state.folder(f1).unwrap().collapsed);

    // Live apply + atomic undo reverts all 3 ops cleanly.
    let applied = state
        .apply_organization_batch("reorg", &good_ops, false, Some(&mut engine))
        .unwrap();
    let batch_id = applied.batch_id.expect("committed batch id");
    assert_eq!(state.folder(f1).unwrap().title, "RenamedRoot");
    assert!(state.folder(f1).unwrap().collapsed);
    assert_eq!(state.window(win1).unwrap().tab_index(tab_stash_1), Some(4));

    state.undo_organization(batch_id).unwrap();
    assert_eq!(state.folder(f1).unwrap().title, "Root");
    assert!(!state.folder(f1).unwrap().collapsed);
    assert_eq!(state.window(win1).unwrap().tab_index(tab_stash_1), Some(1));

    // Deleting a nested folder tree via atomic batch and undoing restores both levels and pins.
    let sub_pin = state
        .add_pin(
            scope,
            Some(f2),
            "Nested Spec",
            "https://omasium.dev/spec",
            state.default_profile_id(),
        )
        .unwrap();
    let del_outcome = state
        .apply_organization_batch(
            "delete-tree",
            &[OrgOp::DeleteFolder { folder_id: f1 }],
            false,
            None,
        )
        .unwrap();
    assert!(state.folder(f1).is_none());
    assert!(state.folder(f2).is_none());
    assert!(state.pin(sub_pin).is_none());
    state
        .undo_organization(del_outcome.batch_id.unwrap())
        .unwrap();
    assert_eq!(state.folder(f1).unwrap().child_folders, vec![f2]);
    assert_eq!(state.folder(f2).unwrap().pins, vec![sub_pin]);
    assert_eq!(state.pin(sub_pin).unwrap().title, "Nested Spec");
    state.validate_invariants().unwrap();
}

#[test]
fn folder_reorder_and_batch_move_tab_to_folder_preserve_view_id_and_undo() {
    let clock = Arc::new(FakeClock::new(1_800_000_000_000));
    let mut engine = FakeEngine::new();
    let mut state = BrowserState::with_clock(clock);

    let win = state.create_window(None).unwrap();
    let scope = OrgScope::Window(win);
    let t1 = state
        .open_tab(
            win,
            "https://docs.rs/omasium",
            OpenTabOptions {
                activate: true,
                ..Default::default()
            },
            &mut engine,
        )
        .unwrap();
    let t2 = state
        .open_tab(
            win,
            "https://github.com/bowerbird-si/omasium",
            OpenTabOptions {
                activate: false,
                ..Default::default()
            },
            &mut engine,
        )
        .unwrap();
    let v1_before = state.tab(t1).unwrap().view_id.expect("live view t1");
    let v2_before = state.tab(t2).unwrap().view_id.expect("live view t2");

    let f_first = state
        .create_folder(scope, None, "First", FolderKind::Dynamic, false)
        .unwrap();
    let f_second = state
        .create_folder(scope, None, "Second", FolderKind::Dynamic, false)
        .unwrap();
    assert_eq!(state.reorder_folder(f_second, 0).unwrap(), 0);
    assert_eq!(
        state
            .top_level_folders(scope)
            .iter()
            .map(|f| f.id)
            .collect::<Vec<_>>(),
        vec![f_second, f_first]
    );

    let steps = vec![
        omasium_core::OrgBatchStep::CreateFolder {
            scope,
            parent_folder_id: None,
            parent_ref: None,
            title: "Docs".into(),
            kind: FolderKind::Dynamic,
            collapsed: false,
            ref_name: Some("docs".into()),
        },
        omasium_core::OrgBatchStep::CreateFolder {
            scope,
            parent_folder_id: None,
            parent_ref: Some("docs".into()),
            title: "Rust".into(),
            kind: FolderKind::Dynamic,
            collapsed: false,
            ref_name: Some("rust".into()),
        },
        omasium_core::OrgBatchStep::MoveTabToFolder {
            tab_id: t1,
            target_folder: None,
            target_folder_ref: Some("rust".into()),
        },
        omasium_core::OrgBatchStep::ReorderFolder {
            folder_id: None,
            folder_ref: Some("docs".into()),
            new_index: 0,
        },
        omasium_core::OrgBatchStep::ReorderTab {
            window_id: win,
            tab_id: t2,
            new_index: 0,
        },
    ];

    // Dry-run mutates zero state.
    let (dry, dry_refs) = state
        .apply_organization_steps("dry", &steps, true, None)
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.batch_id, None);
    assert!(dry_refs.contains_key("docs"));
    assert!(dry_refs.contains_key("rust"));
    assert_eq!(state.effective_tab_folder(t1), None);
    assert_eq!(state.top_level_folders(scope).len(), 2);

    // Live apply groups t1 into newly created depth-2 folder without reloading its ViewId.
    let (applied, refs) = state
        .apply_organization_steps("group-docs", &steps, false, Some(&mut engine))
        .unwrap();
    let batch_id = applied.batch_id.expect("batch_id");
    let docs_id = refs["docs"];
    let rust_id = refs["rust"];
    assert_eq!(state.effective_tab_folder(t1), Some(rust_id));
    assert_eq!(state.tab(t1).unwrap().view_id, Some(v1_before));
    assert_eq!(state.tab(t2).unwrap().view_id, Some(v2_before));
    assert_eq!(state.top_level_folders(scope)[0].id, docs_id);
    assert_eq!(state.window(win).unwrap().tab_index(t2), Some(0));

    // One-step undo restores exact folder order, ungroups t1, removes created folders,
    // and STILL preserves both ViewIds without reloading.
    state.undo_organization(batch_id).unwrap();
    assert!(state.folder(docs_id).is_none());
    assert!(state.folder(rust_id).is_none());
    assert_eq!(state.effective_tab_folder(t1), None);
    assert_eq!(state.tab(t1).unwrap().view_id, Some(v1_before));
    assert_eq!(state.tab(t2).unwrap().view_id, Some(v2_before));
    assert_eq!(state.window(win).unwrap().tab_index(t2), Some(1));
    assert_eq!(
        state
            .top_level_folders(scope)
            .iter()
            .map(|f| f.id)
            .collect::<Vec<_>>(),
        vec![f_second, f_first]
    );
    state.validate_invariants().unwrap();
}

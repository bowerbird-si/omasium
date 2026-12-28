use omasium_broker::{
    BrokerClient, BrokerError, BrokerHost, BrokerServer, DecisionOutcome, LoanScope,
    OrganizeGrantScope, OwnerScope, PairingToken,
};
use omasium_core::{BrowserState, ContentSlot, FakeClock, OpenTabOptions};
use omasium_engine::FakeEngine;
use omasium_protocol::{
    ActionId, ActionRequest, ActionStatus, ApprovalMode, EXIT_DENIED, EXIT_DISCONNECTED, EXIT_OK,
    EXIT_PENDING_DECISION, EXIT_STALE_TARGET, EXIT_UNSUPPORTED, TargetRef,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

fn start_test_broker() -> (
    TempDir,
    BrokerServer<FakeEngine>,
    Arc<Mutex<BrokerHost<FakeEngine>>>,
    PairingToken,
) {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("broker.sock");
    let clock = Arc::new(FakeClock::default());
    let state = BrowserState::with_clock(clock);
    let engine = FakeEngine::new();
    let mut host = BrokerHost::new(state, engine);
    let (_pairing_id, owner_token) = host
        .issue_owner_pairing("local-cli", OwnerScope::default())
        .unwrap();
    let shared = Arc::new(Mutex::new(host));
    let server = BrokerServer::bind(&sock, Arc::clone(&shared)).unwrap();
    (tmp, server, shared, owner_token)
}

#[test]
fn unix_socket_permissions_and_explicit_owner_pairing() {
    let (_tmp, server, shared, owner_token) = start_test_broker();

    // Private per-user Unix socket must have 0600 permissions.
    let mode = fs::metadata(server.socket_path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "broker socket must be 0600, got {mode:o}");

    // Spoofed/empty owner pairing token is rejected; never opens a human window!
    let empty_attempt =
        BrokerClient::connect_owner(server.socket_path(), PairingToken::from_raw(""));
    assert!(matches!(empty_attempt, Err(BrokerError::AuthDenied(_))));
    let forged_attempt = BrokerClient::connect_owner(
        server.socket_path(),
        PairingToken::from_raw("omap_00000000000000000000000000000000"),
    );
    assert!(matches!(forged_attempt, Err(BrokerError::AuthDenied(_))));
    assert_eq!(shared.lock().unwrap().state().windows().len(), 0);

    // Valid broker-issued token connects as Owner.
    let mut client = BrokerClient::connect_owner(server.socket_path(), owner_token).unwrap();
    assert_eq!(client.caller().kind, "owner");

    // Revoking the pairing immediately denies subsequent dispatches on the live socket!
    let pairing_id = client.caller().id.clone();
    assert!(shared.lock().unwrap().revoke_owner_pairing(&pairing_id));
    let resp = client
        .send(&ActionRequest::new("r1", ActionId::new("window.open")))
        .unwrap();
    assert_eq!(resp.status, ActionStatus::Denied);
    assert_eq!(resp.exit_code, EXIT_DENIED);
    assert_eq!(shared.lock().unwrap().state().windows().len(), 0);

    // Shutting down the server cleanly disconnects live clients and removes the socket.
    let sock_path = server.socket_path().to_path_buf();
    server.shutdown();
    assert!(!sock_path.exists());
    let after_shutdown = client.send(&ActionRequest::new("r2", ActionId::new("commands")));
    assert!(
        matches!(
            after_shutdown,
            Err(BrokerError::Disconnected | BrokerError::Io(_))
        ),
        "expected disconnect after shutdown, got {after_shutdown:?}"
    );
    assert_eq!(
        BrokerError::Disconnected.to_action_status().exit_code(),
        EXIT_DISCONNECTED
    );
}

#[test]
fn end_to_end_owner_lifecycle_splits_detach_stash_undo_and_discovery_over_unix_socket() {
    let (_tmp, server, shared, owner_token) = start_test_broker();
    let mut owner = BrokerClient::connect_owner(server.socket_path(), owner_token).unwrap();

    // 1. Discovery: `commands`, `describe`, and `capabilities`.
    let cmds = owner
        .send(&ActionRequest::new("d1", ActionId::new("commands")))
        .unwrap();
    assert_eq!(cmds.status, ActionStatus::Ok);
    assert_eq!(cmds.exit_code, EXIT_OK);
    assert!(cmds.result.as_ref().unwrap()["count"].as_u64().unwrap() >= 90);

    let desc = owner
        .send(
            &ActionRequest::new("d2", ActionId::new("describe"))
                .with_args(json!({ "action": "tab.split" })),
        )
        .unwrap();
    assert_eq!(desc.status, ActionStatus::Ok);
    assert_eq!(
        desc.result.as_ref().unwrap()["spec"]["id"].as_str(),
        Some("tab.split")
    );

    let unknown_desc = owner
        .send(
            &ActionRequest::new("d3", ActionId::new("describe"))
                .with_args(json!({ "action": "nonexistent.verb" })),
        )
        .unwrap();
    assert_eq!(unknown_desc.status, ActionStatus::Unsupported);
    assert_eq!(unknown_desc.exit_code, EXIT_UNSUPPORTED);

    // 2. Open window + list windows.
    let w_open = owner
        .send(&ActionRequest::new("w1", ActionId::new("window.open")))
        .unwrap();
    assert_eq!(w_open.status, ActionStatus::Ok);
    let win_id = w_open.result.as_ref().unwrap()["window_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let w_list = owner
        .send(&ActionRequest::new("w2", ActionId::new("window.list")))
        .unwrap();
    assert_eq!(w_list.status, ActionStatus::Ok);
    assert_eq!(
        w_list.result.as_ref().unwrap()["windows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 3. Open 3 tabs (`tab.open`), verify navigation commits on FakeEngine.
    let t1_resp = owner
        .send(
            &ActionRequest::new("t1", ActionId::new("tab.open"))
                .with_target(TargetRef::window(&win_id))
                .with_args(json!({ "url": "https://omasium.dev/pr/482" })),
        )
        .unwrap();
    assert_eq!(t1_resp.status, ActionStatus::Ok);
    let t1_id = t1_resp.result.as_ref().unwrap()["tab_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let t1_doc = t1_resp.result.as_ref().unwrap()["document_id"]
        .as_u64()
        .unwrap();

    let t2_resp = owner
        .send(
            &ActionRequest::new("t2", ActionId::new("tab.open"))
                .with_target(TargetRef::window(&win_id))
                .with_args(json!({ "url": "https://omasium.dev/docs", "activate": false })),
        )
        .unwrap();
    let t2_id = t2_resp.result.as_ref().unwrap()["tab_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let t3_resp = owner
        .send(
            &ActionRequest::new("t3", ActionId::new("tab.open"))
                .with_target(TargetRef::window(&win_id))
                .with_args(json!({ "url": "https://omasium.dev/notes-draft", "activate": false })),
        )
        .unwrap();
    let t3_id = t3_resp.result.as_ref().unwrap()["tab_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 4. Activate tab (`tab.activate`), verify stale document rejection (`StaleTarget`).
    let act = owner
        .send(
            &ActionRequest::new("t4", ActionId::new("tab.activate"))
                .with_target(TargetRef::tab(&t2_id)),
        )
        .unwrap();
    assert_eq!(act.status, ActionStatus::Ok);

    let mut stale_target = TargetRef::tab(&t1_id);
    stale_target.document_id = Some(t1_doc + 999);
    let stale_resp = owner
        .send(&ActionRequest::new("t5", ActionId::new("tab.activate")).with_target(stale_target))
        .unwrap();
    assert_eq!(stale_resp.status, ActionStatus::StaleTarget);
    assert_eq!(stale_resp.exit_code, EXIT_STALE_TARGET);

    // 5. Split two tabs (`tab.split`), verify ContentSlot::Split, then detach (`tab.detach`) zero-reload!
    let split = owner
        .send(
            &ActionRequest::new("s1", ActionId::new("tab.split"))
                .with_target(TargetRef::window(&win_id))
                .with_args(json!({
                    "tabs": [&t1_id, &t2_id],
                    "axis": "horizontal",
                    "ratio": 0.6,
                })),
        )
        .unwrap();
    assert_eq!(split.status, ActionStatus::Ok);
    {
        let guard = shared.lock().unwrap();
        let w = guard.state().windows()[0];
        assert!(matches!(w.slot, Some(ContentSlot::Split { .. })));
    }

    let live_views_before_detach = shared.lock().unwrap().engine().live_view_count();
    let detach = owner
        .send(
            &ActionRequest::new("s2", ActionId::new("tab.detach"))
                .with_target(TargetRef::tab(&t2_id))
                .with_args(json!({ "fold_rail": true })),
        )
        .unwrap();
    assert_eq!(detach.status, ActionStatus::Ok);
    assert_eq!(detach.result.as_ref().unwrap()["rail_folded"], json!(true));
    assert_eq!(
        shared.lock().unwrap().engine().live_view_count(),
        live_views_before_detach,
        "detach must transfer live view with zero reload"
    );

    // 6. Quick Stash (`organization.stash`) and atomic undo (`organization.undo`).
    // In `win_id`, t1 is active (protected) and t3 is background ordinary -> t3 is stashed!
    let stash = owner
        .send(
            &ActionRequest::new("o1", ActionId::new("organization.stash"))
                .with_target(TargetRef::window(&win_id))
                .with_args(json!({ "label": "Stashed · Test" })),
        )
        .unwrap();
    assert_eq!(stash.status, ActionStatus::Ok);
    let batch_id = stash.result.as_ref().unwrap()["batch_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let stashed_tabs = stash.result.as_ref().unwrap()["stashed_tabs"]
        .as_array()
        .unwrap();
    assert_eq!(stashed_tabs.len(), 1);
    assert_eq!(stashed_tabs[0].as_str(), Some(t3_id.as_str()));

    let undo = owner
        .send(
            &ActionRequest::new("o2", ActionId::new("organization.undo"))
                .with_target(TargetRef::batch(&batch_id)),
        )
        .unwrap();
    assert_eq!(undo.status, ActionStatus::Ok);
    assert_eq!(
        undo.result.as_ref().unwrap()["undone_batch_id"].as_str(),
        Some(batch_id.as_str())
    );

    // 7. Close tab (`tab.close`) and verify closing again returns `StaleTarget`.
    let close = owner
        .send(
            &ActionRequest::new("c1", ActionId::new("tab.close"))
                .with_target(TargetRef::tab(&t3_id)),
        )
        .unwrap();
    assert_eq!(close.status, ActionStatus::Ok);
    let close_again = owner
        .send(
            &ActionRequest::new("c2", ActionId::new("tab.close"))
                .with_target(TargetRef::tab(&t3_id)),
        )
        .unwrap();
    assert_eq!(close_again.status, ActionStatus::StaleTarget);
    assert_eq!(close_again.exit_code, EXIT_STALE_TARGET);

    shared
        .lock()
        .unwrap()
        .state()
        .validate_invariants()
        .unwrap();
}

#[test]
fn authority_enforcement_denies_forbidden_and_private_and_queues_pending_decisions() {
    let (_tmp, server, shared, _owner_token) = start_test_broker();

    // Seed two ordinary windows + one Private window + tabs + folders + OrganizeGrant + Loan.
    let (win1, win2, priv_win, t1, _t2, priv_tab, win2_folder, org_grant_id, org_token, loan_token) = {
        let mut guard = shared.lock().unwrap();
        let (state, engine) = guard.state_and_engine_mut();
        let win1 = state.create_window(None).unwrap();
        let win2 = state.create_window(None).unwrap();
        let priv_win = state.create_private_window().unwrap();
        let win2_folder = state
            .create_folder(
                omasium_core::OrgScope::Window(win2),
                None,
                "Win2 Private Scope",
                omasium_core::FolderKind::Pinned,
                false,
            )
            .unwrap();

        let t1 = state
            .open_tab(
                win1,
                "https://omasium.dev/a",
                OpenTabOptions::default(),
                engine,
            )
            .unwrap();
        let t2 = state
            .open_tab(
                win1,
                "https://omasium.dev/b",
                OpenTabOptions {
                    activate: false,
                    ..OpenTabOptions::default()
                },
                engine,
            )
            .unwrap();
        let priv_tab = state
            .open_tab(
                priv_win,
                "https://bank.example/private",
                OpenTabOptions::default(),
                engine,
            )
            .unwrap();
        state.process_engine_events(engine).unwrap();
        let t1_doc = state.tab(t1).unwrap().current_document_id;

        let (org_grant_id, org_token) = guard
            .issue_organize_grant(
                "t3-organize",
                OrganizeGrantScope {
                    workspace_id: None,
                    window_id: Some(win1),
                },
            )
            .unwrap();
        let (_loan_id, loan_token) = guard
            .issue_loan(LoanScope {
                tab_id: t1,
                document_id: t1_doc,
                text_snapshot: "Selected PR summary".into(),
                expires_at_ms: None,
            })
            .unwrap();
        (
            win1,
            win2,
            priv_win,
            t1,
            t2,
            priv_tab,
            win2_folder,
            org_grant_id,
            org_token,
            loan_token,
        )
    };

    let initial_win_count = shared.lock().unwrap().state().windows().len();

    // --- 1. ExternalClient strict denials ---
    let mut ext = BrokerClient::connect_external(server.socket_path(), "codex-t3").unwrap();
    for forbidden in [
        "note.read",
        "note.append",
        "note.path",
        "ext.list",
        "ext.install",
        "setup.vault",
        "auth.passkey_check",
        "auth.passkey_ceremony",
        "tab.open",
        "tab.close",
        "tab.detach",
        "window.open",
        "organization.stash",
        "supervision.decision_approve",
    ] {
        let resp = ext
            .send(
                &ActionRequest::new("ext-deny", ActionId::new(forbidden))
                    .with_target(TargetRef::window(win1.to_string()))
                    .with_args(json!({ "url": "https://example.com" })),
            )
            .unwrap();
        assert_eq!(
            resp.status,
            ActionStatus::Denied,
            "external client must be denied '{forbidden}'"
        );
        assert_eq!(resp.exit_code, EXIT_DENIED);
    }

    // ExternalClient cannot use `--focused`, target Private windows, or request grants for `note.*`/`ext.*`.
    let focused_resp = ext
        .send(
            &ActionRequest::new("ext-foc", ActionId::new("tab.open"))
                .with_target(TargetRef::focused())
                .with_approval_mode(ApprovalMode::RequestApproval)
                .with_args(json!({ "url": "https://example.com" })),
        )
        .unwrap();
    assert_eq!(focused_resp.status, ActionStatus::Denied);

    let priv_resp = ext
        .send(
            &ActionRequest::new("ext-priv", ActionId::new("tab.open"))
                .with_target(TargetRef::window(priv_win.to_string()))
                .with_approval_mode(ApprovalMode::RequestApproval)
                .with_args(json!({ "url": "https://example.com" })),
        )
        .unwrap();
    assert_eq!(priv_resp.status, ActionStatus::Denied);

    let note_grant_req = ext
        .send(
            &ActionRequest::new("ext-note-grant", ActionId::new("supervision.request_grant"))
                .with_args(json!({ "requested_action": "note.read" })),
        )
        .unwrap();
    assert_eq!(note_grant_req.status, ActionStatus::Denied);

    // Never falls back to opening a human window on denial!
    assert_eq!(
        shared.lock().unwrap().state().windows().len(),
        initial_win_count
    );

    // --- 2. Human approval flow (`PendingDecision` + cannot self-approve + chrome approval) ---
    let pending = ext
        .send(
            &ActionRequest::new("ext-req-open", ActionId::new("tab.open"))
                .with_target(TargetRef::window(win1.to_string()))
                .with_approval_mode(ApprovalMode::RequestApproval)
                .with_args(json!({ "url": "https://docs.rs/gpui" })),
        )
        .unwrap();
    assert_eq!(pending.status, ActionStatus::PendingDecision);
    assert_eq!(pending.exit_code, EXIT_PENDING_DECISION);
    let decision_id = pending
        .decision_id
        .clone()
        .expect("PendingDecision must carry decision_id");

    // External caller cannot approve its own decision.
    let self_approve = ext
        .send(
            &ActionRequest::new("ext-self", ActionId::new("supervision.decision_approve"))
                .with_args(json!({ "decision_id": &decision_id })),
        )
        .unwrap();
    assert_eq!(self_approve.status, ActionStatus::Denied);

    // Trusted browser chrome approves the decision -> external client can now execute `tab.open` on win1!
    shared
        .lock()
        .unwrap()
        .resolve_decision(&decision_id, DecisionOutcome::Approve)
        .unwrap();
    let approved_open = ext
        .send(
            &ActionRequest::new("ext-open-ok", ActionId::new("tab.open"))
                .with_target(TargetRef::window(win1.to_string()))
                .with_args(json!({ "url": "https://docs.rs/gpui" })),
        )
        .unwrap();
    assert_eq!(approved_open.status, ActionStatus::Ok);

    // Entering Private Step immediately suspends external commands even with an active grant!
    shared.lock().unwrap().enter_private_step(None);
    let suspended = ext
        .send(
            &ActionRequest::new("ext-susp", ActionId::new("tab.open"))
                .with_target(TargetRef::window(win1.to_string()))
                .with_args(json!({ "url": "https://docs.rs/after-private-step" })),
        )
        .unwrap();
    assert_eq!(suspended.status, ActionStatus::Denied);
    shared.lock().unwrap().leave_private_step(None);

    // --- 3. OrganizeGrant scoped metadata + undoable stash, strict denials elsewhere ---
    let mut org = BrokerClient::connect_organize_grant(server.socket_path(), org_token).unwrap();

    // `window.list` returns ONLY granted non-private `win1` (never `priv_win` or out-of-scope `win2`).
    let org_wins = org
        .send(&ActionRequest::new("org-w", ActionId::new("window.list")))
        .unwrap();
    assert_eq!(org_wins.status, ActionStatus::Ok);
    let listed = org_wins.result.as_ref().unwrap()["windows"]
        .as_array()
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0]["window_id"].as_str(),
        Some(win1.to_string().as_str())
    );

    // Allowed: stash + undo on granted `win1`.
    let org_stash = org
        .send(
            &ActionRequest::new("org-s", ActionId::new("organization.stash"))
                .with_target(TargetRef::window(win1.to_string())),
        )
        .unwrap();
    assert_eq!(org_stash.status, ActionStatus::Ok);
    let org_undo = org
        .send(&ActionRequest::new(
            "org-u",
            ActionId::new("organization.undo"),
        ))
        .unwrap();
    assert_eq!(org_undo.status, ActionStatus::Ok);

    // Allowed: create folders, reorder folder, move tab into folder, inspect snapshot + tab.list.
    let f_a = org
        .send(
            &ActionRequest::new("org-fa", ActionId::new("folder.create"))
                .with_target(TargetRef::window(win1.to_string()))
                .with_args(json!({ "title": "Alpha", "kind": "dynamic" })),
        )
        .unwrap();
    assert_eq!(f_a.status, ActionStatus::Ok, "{f_a:?}");
    let f_b = org
        .send(
            &ActionRequest::new("org-fb", ActionId::new("folder.create"))
                .with_target(TargetRef::window(win1.to_string()))
                .with_args(json!({ "title": "Beta", "kind": "dynamic" })),
        )
        .unwrap();
    assert_eq!(f_b.status, ActionStatus::Ok, "{f_b:?}");
    let fb_id = f_b.result.as_ref().unwrap()["folder_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let reordered = org
        .send(
            &ActionRequest::new("org-reord", ActionId::new("folder.reorder"))
                .with_target(TargetRef {
                    folder_id: Some(fb_id.clone()),
                    ..TargetRef::default()
                })
                .with_args(json!({ "index": 0 })),
        )
        .unwrap();
    assert_eq!(reordered.status, ActionStatus::Ok, "{reordered:?}");
    assert_eq!(reordered.result.as_ref().unwrap()["index"], json!(0));

    let moved_tab = org
        .send(
            &ActionRequest::new("org-mv", ActionId::new("tab.move"))
                .with_target(TargetRef::tab(t1.to_string()))
                .with_args(json!({ "folder_id": fb_id })),
        )
        .unwrap();
    assert_eq!(moved_tab.status, ActionStatus::Ok, "{moved_tab:?}");
    let org_snap = org
        .send(&ActionRequest::new(
            "org-snap",
            ActionId::new("organization.snapshot"),
        ))
        .unwrap();
    assert_eq!(org_snap.status, ActionStatus::Ok);
    assert!(
        org_snap.result.as_ref().unwrap()["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["folder_id"] == json!(fb_id))
    );
    let org_tabs = org
        .send(&ActionRequest::new("org-tl", ActionId::new("tab.list")))
        .unwrap();
    assert_eq!(org_tabs.status, ActionStatus::Ok);
    assert!(
        org_tabs.result.as_ref().unwrap()["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["tab_id"] == json!(t1.to_string()) && t["folder_id"] == json!(fb_id))
    );

    // Denied: `note.*`, `ext.*`, `setup.vault`, `auth.*`, Private window, out-of-scope `win2`, unapproved `tab.open`/`tab.close`.
    for (act, target) in [
        ("note.read", TargetRef::tab(t1.to_string())),
        ("ext.list", TargetRef::default()),
        ("setup.vault", TargetRef::default()),
        ("auth.passkey_check", TargetRef::default()),
        (
            "organization.stash",
            TargetRef::window(priv_win.to_string()),
        ),
        ("organization.stash", TargetRef::window(win2.to_string())),
        ("tab.open", TargetRef::window(win1.to_string())),
        ("tab.close", TargetRef::tab(t1.to_string())),
        ("tab.close", TargetRef::tab(priv_tab.to_string())),
        ("tab.detach", TargetRef::tab(t1.to_string())),
        (
            "folder.delete",
            TargetRef {
                folder_id: Some(win2_folder.to_string()),
                ..TargetRef::default()
            },
        ),
        ("global_pin.add", TargetRef::default()),
    ] {
        let resp = org
            .send(
                &ActionRequest::new("org-deny", ActionId::new(act))
                    .with_target(target)
                    .with_args(json!({ "url": "https://example.com", "home_url": "https://example.com", "title": "X" })),
            )
            .unwrap();
        assert_eq!(
            resp.status,
            ActionStatus::Denied,
            "OrganizeGrant must be denied '{act}'"
        );
    }

    // OrganizeGrant cannot smuggle an out-of-scope folder or Private window inside `organization.apply` ops!
    let smuggled_batch = org
        .send(
            &ActionRequest::new("org-smuggle", ActionId::new("organization.apply")).with_args(
                json!({
                    "ops": [
                        { "DeleteFolder": { "folder_id": win2_folder } }
                    ]
                }),
            ),
        )
        .unwrap();
    assert_eq!(smuggled_batch.status, ActionStatus::Denied);

    // Protocol version mismatch returns Unsupported (exit code 12).
    let mut bad_ver = ActionRequest::new("bad-v", ActionId::new("commands"));
    bad_ver.protocol_version = 999;
    let bad_ver_resp = org.send(&bad_ver).unwrap();
    assert_eq!(bad_ver_resp.status, ActionStatus::Unsupported);
    assert_eq!(bad_ver_resp.exit_code, EXIT_UNSUPPORTED);

    // Owner calling a HumanDecisionOnly action (`sync.pair`) receives PendingDecision with decision_id.
    let mut owner_cli = BrokerClient::connect_owner(server.socket_path(), _owner_token).unwrap();
    let pair_pending = owner_cli
        .send(&ActionRequest::new("own-pair", ActionId::new("sync.pair")))
        .unwrap();
    assert_eq!(pair_pending.status, ActionStatus::PendingDecision);
    assert_eq!(pair_pending.exit_code, EXIT_PENDING_DECISION);
    assert!(pair_pending.decision_id.is_some());

    // Revoking OrganizeGrant immediately denies further calls on the live socket.
    assert!(shared.lock().unwrap().revoke_organize_grant(&org_grant_id));
    let after_revoke = org
        .send(&ActionRequest::new("org-rev", ActionId::new("window.list")))
        .unwrap();
    assert_eq!(after_revoke.status, ActionStatus::Denied);

    // --- 4. Loan caller: can read loaned snapshot only; denied mutations; stale on navigation ---
    let mut loan = BrokerClient::connect_loan(server.socket_path(), loan_token).unwrap();
    let read = loan
        .send(&ActionRequest::new("l1", ActionId::new("loan.read")))
        .unwrap();
    assert_eq!(read.status, ActionStatus::Ok);
    assert_eq!(
        read.result.as_ref().unwrap()["text"].as_str(),
        Some("Selected PR summary")
    );
    let loan_mutate = loan
        .send(
            &ActionRequest::new("l2", ActionId::new("tab.open"))
                .with_target(TargetRef::window(win1.to_string()))
                .with_args(json!({ "url": "https://example.com" })),
        )
        .unwrap();
    assert_eq!(loan_mutate.status, ActionStatus::Denied);

    // Navigating the source tab replaces its document -> Loan becomes stale & revoked!
    {
        let mut guard = shared.lock().unwrap();
        let (state, engine) = guard.state_and_engine_mut();
        state
            .navigate_tab(t1, "https://omasium.dev/navigated", engine)
            .unwrap();
        state.process_engine_events(engine).unwrap();
    }
    let stale_loan = loan
        .send(&ActionRequest::new("l3", ActionId::new("loan.read")))
        .unwrap();
    assert_eq!(stale_loan.status, ActionStatus::StaleTarget);
}

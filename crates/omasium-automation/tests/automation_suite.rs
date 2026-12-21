//! Comprehensive Phase 9 test suite for `omasium-automation` (`BWB-1595`,
//! `BWB-1596`, `BWB-1597`, `BWB-1599`).

use omasium_automation::{
    AbortReason, ActionKind, ActionOptions, ActionabilityCheck, ActionabilityEngine,
    AutomationError, BoundingBox, BrokerDispatcher, CancelReason, CancelToken,
    CdpActionabilityPlanner, CdpBindTransport, ComputedVisibility, ConsoleEvent, DevCdpError,
    DevCdpGuard, DevCdpSessionState, DevEvalGrant, DevProfileKind, DialogEvent, DownloadEvent,
    FakeElement, FakeFrame, FakeOverlay, FakePage, FakePageBackend, FrameLocator, Locator,
    LocatorFilter, LuaWorkflowConfig, LuaWorkflowLimits, NetworkRequest, NetworkResponse,
    PageBackend, PageErrorEvent, PageEvent, REDACTED_PLACEHOLDER, RoleOptions, RouteAction,
    RouteHandler, ScreenshotOptions, SessionAuthority, TraceRecorder, UrlPattern, WaitOptions,
    discover_workflows, expect_console, expect_dialog, expect_download, expect_navigation,
    expect_popup, expect_response, resolve_strict, run_lua_workflow, wait_for_url,
};
use omasium_broker::{BrokerHost, CallerIdentity, ClientHandshake, OwnerScope};
use omasium_core::BrowserState;
use omasium_engine::FakeEngine;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn fast_action_opts(timeout_ms: u64) -> ActionOptions {
    ActionOptions {
        timeout_ms,
        poll_interval_ms: 1,
        force: false,
        trial: false,
    }
}

fn fast_wait_opts(timeout_ms: u64) -> WaitOptions {
    WaitOptions {
        timeout_ms,
        poll_interval_ms: 1,
    }
}

fn make_owner_broker() -> (Arc<Mutex<BrokerHost<FakeEngine>>>, CallerIdentity) {
    let engine = FakeEngine::new();
    let mut state = BrowserState::new();
    let _win = state.create_window(None).expect("create ordinary window");
    let mut host = BrokerHost::new(state, engine);
    let (_pair_id, token) = host
        .issue_owner_pairing("test-owner", OwnerScope::default())
        .expect("issue owner pairing");
    let caller = host
        .authenticate(&ClientHandshake::Owner { token })
        .expect("authenticate owner");
    (Arc::new(Mutex::new(host)), caller)
}

fn make_external_broker() -> (Arc<Mutex<BrokerHost<FakeEngine>>>, CallerIdentity) {
    let engine = FakeEngine::new();
    let mut state = BrowserState::new();
    let _win = state.create_window(None).expect("create ordinary window");
    let mut host = BrokerHost::new(state, engine);
    let caller = host
        .authenticate(&ClientHandshake::External {
            client_id: "t3-agent".to_owned(),
        })
        .expect("authenticate external");
    (Arc::new(Mutex::new(host)), caller)
}

// =============================================================================
// 1. Composable Locator Parsing, Shadow DOM, OOPIF Frames, Strict Mode & Refs
// =============================================================================

#[test]
fn locator_parsing_chaining_filters_shadow_dom_and_oopif_chains() {
    // Parse every supported Playwright-style selector syntax.
    let chained = Locator::parse(r#"role=dialog >> role=button[name="Save"][exact]"#).unwrap();
    assert_eq!(chained.segments.len(), 2);
    assert!(!chained.crosses_frames());

    let _text = Locator::parse(r#"text="Confirm Order""#).unwrap();
    let _label = Locator::parse(r#"label="Reviewer Name""#).unwrap();
    let _ph = Locator::parse(r#"placeholder="Search docs...""#).unwrap();
    let _tid = Locator::parse(r#"testid="submit-btn""#).unwrap();
    let _css = Locator::parse(r#"css=form.review button.primary"#).unwrap();
    let _nth = Locator::parse(r#"role=listitem >> nth=1"#).unwrap();
    let _ref_loc = Locator::parse("@e14").unwrap();
    assert_eq!(_ref_loc.as_snapshot_ref(), Some(("@e14", None)));

    // Build a multi-frame page with open Shadow DOM + cross-origin OOPIF iframe.
    let mut page = FakePage::new("t1", "https://app.local/checkout", "Checkout");

    // Dialog containing a Save button, plus an outside Save button (proving chaining scopes strictly).
    page.add_element(FakeElement::new("dlg", "div", "dialog").with_name("Confirm Checkout"));
    page.add_element(
        FakeElement::new("btn_save_in_dlg", "button", "button")
            .with_parent("dlg")
            .with_name("Save")
            .with_test_id("dlg-save"),
    );
    page.add_element(FakeElement::new("btn_save_outside", "button", "button").with_name("Save"));

    // Filterable rows (`has_text`, `has_not_text`, `has_locator`).
    page.add_element(FakeElement::new("row1", "li", "listitem").with_text("Alpha item"));
    page.add_element(
        FakeElement::new("row1_badge", "span", "status")
            .with_parent("row1")
            .with_text("Ready"),
    );
    page.add_element(FakeElement::new("row2", "li", "listitem").with_text("Beta item archived"));
    page.add_element(
        FakeElement::new("row2_badge", "span", "status")
            .with_parent("row2")
            .with_text("Archived"),
    );

    // Open Shadow DOM button.
    page.add_element(
        FakeElement::new("shadow_btn", "button", "button")
            .with_name("Shadow Pay")
            .in_shadow_dom(),
    );

    // Nested cross-origin OOPIF iframe chain: main -> iframe#outer -> iframe#billing-oopif.
    page.add_frame(FakeFrame {
        frame_id: "outer_frame".to_owned(),
        parent_frame_id: Some("main".to_owned()),
        host_element_id: Some("iframe_outer".to_owned()),
        url: "https://app.local/embed".to_owned(),
        is_oopif: false,
        cdp_session_id: None,
    });
    page.add_frame(FakeFrame {
        frame_id: "billing_oopif".to_owned(),
        parent_frame_id: Some("outer_frame".to_owned()),
        host_element_id: Some("iframe_billing".to_owned()),
        url: "https://payments.cross-origin.test/card".to_owned(),
        is_oopif: true,
        cdp_session_id: Some("oopif_sess_99".to_owned()),
    });
    page.add_element(
        FakeElement::new("iframe_outer", "iframe", "iframe")
            .with_id_attr("outer")
            .with_child_frame("outer_frame"),
    );
    page.add_element(
        FakeElement::new("iframe_billing", "iframe", "iframe")
            .in_frame("outer_frame")
            .with_id_attr("billing-oopif")
            .with_child_frame("billing_oopif"),
    );
    page.add_element(
        FakeElement::new("oopif_pay_btn", "button", "button")
            .in_frame("billing_oopif")
            .with_name("Authorize Cross-Origin Payment"),
    );

    let mut backend = FakePageBackend::with_page(page);

    // Chained `role=dialog >> role=button[name="Save"][exact]` matches ONLY the dialog button.
    let dlg_matches = backend.resolve_locator("t1", &chained).unwrap();
    assert_eq!(dlg_matches.len(), 1);
    assert_eq!(dlg_matches[0].node_id, "btn_save_in_dlg");

    // `.filter(has_text / has_not_text / has_locator)` narrows listitems cleanly.
    let filtered_loc = Locator::from_role("listitem", RoleOptions::default())
        .filter(LocatorFilter::has_text("item"))
        .filter(LocatorFilter::has_not_text("archived"))
        .filter(LocatorFilter::has_locator(Locator::from_text(
            "Ready", true,
        )));
    let row_matches = backend.resolve_locator("t1", &filtered_loc).unwrap();
    assert_eq!(row_matches.len(), 1);
    assert_eq!(row_matches[0].node_id, "row1");

    // `.first()`, `.last()`, `.nth(1)` disambiguate cleanly.
    let second_save = Locator::parse(r#"role=button[name="Save"]"#)
        .unwrap()
        .last();
    let last_matches = backend.resolve_locator("t1", &second_save).unwrap();
    assert_eq!(last_matches.len(), 1);
    assert_eq!(last_matches[0].node_id, "btn_save_outside");

    // Open Shadow DOM piercing works by default and can be disabled.
    let shadow_loc = Locator::from_role(
        "button",
        RoleOptions {
            name: Some("Shadow Pay".to_owned()),
            exact: true,
            ..RoleOptions::default()
        },
    );
    let shadow_hit = backend.resolve_locator("t1", &shadow_loc).unwrap();
    assert_eq!(shadow_hit.len(), 1);
    assert!(shadow_hit[0].in_shadow_dom);

    let no_pierce = shadow_loc.clone().pierce_shadow_dom(false);
    assert!(
        backend
            .resolve_locator("t1", &no_pierce)
            .unwrap()
            .is_empty()
    );

    // Nested cross-origin OOPIF frame locator chain resolves across both frames!
    let oopif_loc = FrameLocator::parse("iframe#outer")
        .unwrap()
        .frame_locator("iframe#billing-oopif")
        .unwrap()
        .get_by_role(
            "button",
            RoleOptions {
                name: Some("Authorize Cross-Origin Payment".to_owned()),
                ..RoleOptions::default()
            },
        );
    let oopif_matches = backend.resolve_locator("t1", &oopif_loc).unwrap();
    assert_eq!(oopif_matches.len(), 1);
    assert_eq!(oopif_matches[0].node_id, "oopif_pay_btn");
    assert_eq!(oopif_matches[0].frame_id, "billing_oopif");

    // Compiled CEF 158 resolution plan MUST enable flattened Target.setAutoAttach for OOPIFs!
    let plan = oopif_loc.compile_resolution_plan();
    assert!(plan.enable_oopif_auto_attach);
    assert!(plan.pierce_open_shadow_dom);
    assert_eq!(plan.frame_hops.len(), 2);
    assert!(plan.steps.iter().any(|cmd| {
        cmd.method == "Target.setAutoAttach"
            && cmd.params.get("flatten") == Some(&json!(true))
            && cmd.params.get("autoAttach") == Some(&json!(true))
    }));
}

#[test]
fn strict_mode_ambiguity_and_stale_snapshot_ref_rejection() {
    let mut page = FakePage::new("t1", "https://app.local/items", "Items");
    page.add_element(FakeElement::new("b1", "button", "button").with_name("Duplicate Action"));
    page.add_element(FakeElement::new("b2", "button", "button").with_name("Duplicate Action"));
    let mut backend = FakePageBackend::with_page(page);

    // Take snapshot at revision 1 so candidates carry compact refs (@e1, @e2).
    let snap = backend.snapshot("t1").unwrap();
    assert_eq!(snap.document_revision, 1);
    assert_eq!(snap.nodes.len(), 2);
    let ref_b1 = snap.nodes[0].ref_id.clone();
    assert_eq!(ref_b1, "@e1");

    // Strict mode violation on ambiguous locator returns useful candidate summaries!
    let dup_loc = Locator::parse(r#"role=button[name="Duplicate Action"]"#).unwrap();
    let probes = backend.resolve_locator("t1", &dup_loc).unwrap();
    let err = resolve_strict(&dup_loc, probes, |p| p.to_candidate_summary()).unwrap_err();
    match err {
        AutomationError::AmbiguousMatch { candidates, .. } => {
            assert_eq!(candidates.len(), 2);
            assert_eq!(candidates[0].role, "button");
            assert_eq!(candidates[0].name, "Duplicate Action");
            assert_eq!(candidates[0].ref_id.as_deref(), Some("@e1"));
            assert_eq!(candidates[1].ref_id.as_deref(), Some("@e2"));
            assert_eq!(candidates[0].frame_id, "main");
        }
        other => panic!("expected AmbiguousMatch, got {other:?}"),
    }

    // Compact snapshot ref resolves at revision 1.
    let ref_loc = Locator::parse(&ref_b1).unwrap();
    let resolved = backend.resolve_locator("t1", &ref_loc).unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].node_id, "b1");

    // Bump document revision (simulating rerender / navigation) -> old `@e1` MUST fail as StaleSnapshotRef!
    backend.page_mut("t1").unwrap().bump_revision();
    let stale_err = backend.resolve_locator("t1", &ref_loc).unwrap_err();
    assert_eq!(
        stale_err,
        AutomationError::StaleSnapshotRef {
            ref_id: "@e1".to_owned(),
            expected_revision: 1,
            current_revision: 2,
        }
    );
}

// =============================================================================
// 2. All 5 Actionability Checks Tested Individually Against FakePageBackend
// =============================================================================

#[test]
fn actionability_all_five_checks_and_structured_timeout_diagnostics() {
    let cancel = CancelToken::new();

    // --- Check 1: Attached ---
    {
        let mut page = FakePage::new("t1", "https://app.local/a", "Attach");
        page.add_element(
            FakeElement::new("late_btn", "button", "button")
                .with_name("Late")
                .with_attach_at_frame(3),
        );
        let mut backend = FakePageBackend::with_page(page);
        let loc = Locator::parse(r#"role=button[name="Late"]"#).unwrap();
        let outcome =
            ActionabilityEngine::click(&mut backend, "t1", &loc, &fast_action_opts(500), &cancel)
                .unwrap();
        assert_eq!(outcome.target.node_id, "late_btn");
        assert!(outcome.frames_observed >= 5); // 3 frames to attach + 2 frames stability

        // Permanently missing element times out reporting ActionabilityCheck::Attached.
        let missing = Locator::parse(r#"role=button[name="Ghost"]"#).unwrap();
        let err = ActionabilityEngine::click(
            &mut backend,
            "t1",
            &missing,
            &fast_action_opts(25),
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AutomationError::Timeout {
                failing_check: Some(ActionabilityCheck::Attached),
                ..
            }
        ));
    }

    // --- Check 2: Visible ---
    {
        let mut page = FakePage::new("t1", "https://app.local/v", "Visible");
        page.add_element(
            FakeElement::new("fade_btn", "button", "button")
                .with_name("Reveal")
                .with_visible_at_frame(3),
        );
        let mut hidden_forever =
            FakeElement::new("hidden_btn", "button", "button").with_name("Hidden");
        hidden_forever.visibility = ComputedVisibility {
            opacity: 0.0,
            ..ComputedVisibility::default()
        };
        page.add_element(hidden_forever);

        let mut backend = FakePageBackend::with_page(page);
        let loc_ok = Locator::parse(r#"role=button[name="Reveal"]"#).unwrap();
        ActionabilityEngine::click(&mut backend, "t1", &loc_ok, &fast_action_opts(500), &cancel)
            .unwrap();

        let loc_fail = Locator::parse(r#"role=button[name="Hidden"]"#).unwrap();
        let err = ActionabilityEngine::click(
            &mut backend,
            "t1",
            &loc_fail,
            &fast_action_opts(25),
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AutomationError::Timeout {
                failing_check: Some(ActionabilityCheck::Visible),
                ..
            }
        ));
    }

    // --- Check 3: Stable (2 consecutive frames with identical bounding box) ---
    {
        let mut page = FakePage::new("t1", "https://app.local/s", "Stable");
        // Animating button slides down across frames 0..=3, then rests at y=200 from frame 3 onward.
        page.add_element(
            FakeElement::new("sliding_btn", "button", "button")
                .with_name("Slide In")
                .with_box_schedule(vec![
                    BoundingBox::new(10.0, 50.0, 120.0, 40.0),
                    BoundingBox::new(10.0, 100.0, 120.0, 40.0),
                    BoundingBox::new(10.0, 150.0, 120.0, 40.0),
                    BoundingBox::new(10.0, 200.0, 120.0, 40.0),
                ]),
        );
        let mut backend = FakePageBackend::with_page(page);
        let loc = Locator::parse(r#"role=button[name="Slide In"]"#).unwrap();
        let outcome =
            ActionabilityEngine::click(&mut backend, "t1", &loc, &fast_action_opts(500), &cancel)
                .unwrap();
        // Click MUST have occurred only after settling at y=200 (center y=220) for 2 consecutive frames!
        assert!((outcome.target.point.1 - 220.0).abs() < 0.01);
        assert!(outcome.frames_observed >= 5);
        assert_eq!(backend.recorded_actions().len(), 1);
    }

    // --- Check 4: Enabled ---
    {
        let mut page = FakePage::new("t1", "https://app.local/e", "Enabled");
        page.add_element(
            FakeElement::new("async_submit", "button", "button")
                .with_name("Submit Async")
                .with_enable_at_frame(4),
        );
        page.add_element(
            FakeElement::new("stuck_disabled", "button", "button")
                .with_name("Locked")
                .with_disabled(true),
        );
        let mut backend = FakePageBackend::with_page(page);
        let loc_ok = Locator::parse(r#"role=button[name="Submit Async"]"#).unwrap();
        ActionabilityEngine::click(&mut backend, "t1", &loc_ok, &fast_action_opts(500), &cancel)
            .unwrap();

        let loc_fail = Locator::parse(r#"role=button[name="Locked"]"#).unwrap();
        let err = ActionabilityEngine::click(
            &mut backend,
            "t1",
            &loc_fail,
            &fast_action_opts(25),
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AutomationError::Timeout {
                failing_check: Some(ActionabilityCheck::Enabled),
                ..
            }
        ));
    }

    // --- Check 5: ReceivesEvents (hit-test occlusion & descendant pass-through) ---
    {
        let mut page = FakePage::new("t1", "https://app.local/r", "Occlusion");
        let btn_box = BoundingBox::new(100.0, 100.0, 140.0, 44.0);
        page.add_element(
            FakeElement::new("pay_btn", "button", "button")
                .with_name("Pay Now")
                .with_box(btn_box),
        );
        // Descendant span sitting right on top of the button center MUST still pass ReceivesEvents!
        page.add_element(
            FakeElement::new("pay_label", "span", "text")
                .with_parent("pay_btn")
                .with_text("Pay Now")
                .with_box(btn_box),
        );
        // Temporary modal blocks hit-test until frame 4, then clears.
        page.add_overlay(FakeOverlay {
            node_id: "cookie_modal".to_owned(),
            frame_id: "main".to_owned(),
            bounding_box: BoundingBox::new(0.0, 0.0, 500.0, 500.0),
            clears_at_frame: Some(4),
        });
        let mut backend = FakePageBackend::with_page(page);
        let loc = Locator::parse(r#"role=button[name="Pay Now"]"#).unwrap();
        let outcome =
            ActionabilityEngine::click(&mut backend, "t1", &loc, &fast_action_opts(500), &cancel)
                .unwrap();
        assert_eq!(outcome.target.node_id, "pay_btn");

        // Now add a permanent sticky header overlay -> MUST time out with ReceivesEvents naming occluder!
        backend.page_mut("t1").unwrap().add_overlay(FakeOverlay {
            node_id: "sticky_header_banner".to_owned(),
            frame_id: "main".to_owned(),
            bounding_box: BoundingBox::new(0.0, 0.0, 500.0, 500.0),
            clears_at_frame: None,
        });
        let err =
            ActionabilityEngine::click(&mut backend, "t1", &loc, &fast_action_opts(25), &cancel)
                .unwrap_err();
        match err {
            AutomationError::Timeout {
                failing_check,
                last_reason,
                ..
            } => {
                assert_eq!(failing_check, Some(ActionabilityCheck::ReceivesEvents));
                assert!(last_reason.contains("sticky_header_banner"));
            }
            other => panic!("expected ReceivesEvents timeout, got {other:?}"),
        }
    }

    // Verify CDP actionability planner emits flattened OOPIF commands for all 5 checks.
    let cdp_cmds = CdpActionabilityPlanner::plan_checks(
        Some("oopif_sess_99"),
        42,
        ActionKind::Click,
        Some((120.0, 80.0)),
    );
    assert!(
        cdp_cmds
            .iter()
            .all(|c| c.session_id.as_deref() == Some("oopif_sess_99"))
    );
    assert!(cdp_cmds.iter().any(|c| c.method == "DOM.describeNode"));
    assert!(
        cdp_cmds
            .iter()
            .any(|c| c.method == "CSS.getComputedStyleForNode")
    );
    assert!(
        cdp_cmds
            .iter()
            .any(|c| c.method == "DOM.getNodeForLocation")
    );
}

// =============================================================================
// 3. Race-Free Compound Event Waiters (Synchronous Events Never Missed!)
// =============================================================================

#[test]
fn race_free_waiters_catch_synchronous_download_popup_response_navigation_console_dialog() {
    let cancel = CancelToken::new();
    let mut page = FakePage::new("t1", "https://app.local/reports", "Reports");
    page.add_element(FakeElement::new("dl_btn", "button", "button").with_name("Export CSV"));
    page.add_element(FakeElement::new("pop_btn", "button", "button").with_name("Open Preview"));
    page.add_element(FakeElement::new("api_btn", "button", "button").with_name("Refresh Data"));
    page.add_element(FakeElement::new("nav_btn", "button", "button").with_name("Next Page"));
    page.add_element(FakeElement::new("log_btn", "button", "button").with_name("Log & Alert"));

    let mut backend = FakePageBackend::with_page(page);

    // Every trigger emits its event SYNCHRONOUSLY inside `dispatch_click`!
    backend.on_click(
        "t1",
        "dl_btn",
        Arc::new(|b, _| {
            b.emit_download(
                "t1",
                DownloadEvent {
                    download_id: "dl_01".to_owned(),
                    url: "https://app.local/files/q4.csv".to_owned(),
                    suggested_filename: "q4.csv".to_owned(),
                    path: Some("/tmp/q4.csv".to_owned()),
                    bytes_total: 4096,
                    mime_type: Some("text/csv".to_owned()),
                    state: "completed".to_owned(),
                    timestamp_ms: 10,
                },
            );
        }),
    );

    backend.on_click(
        "t1",
        "pop_btn",
        Arc::new(|b, _| {
            let mut popup = FakePage::new("popup_1", "https://app.local/preview", "Report Preview");
            popup.add_element(FakeElement::new("pop_ok", "button", "button").with_name("Approve"));
            b.spawn_popup("t1", popup);
        }),
    );

    backend.on_click(
        "t1",
        "api_btn",
        Arc::new(|b, _| {
            let _ = b.dispatch_network_request(
                "t1",
                NetworkRequest {
                    request_id: "req_sync_1".to_owned(),
                    method: "GET".to_owned(),
                    url: "https://app.local/api/v2/summary".to_owned(),
                    headers: BTreeMap::new(),
                    post_data: None,
                    resource_type: "fetch".to_owned(),
                    frame_id: "main".to_owned(),
                    timestamp_ms: 20,
                },
            );
        }),
    );

    backend.on_click(
        "t1",
        "nav_btn",
        Arc::new(|b, _| {
            let _ = b.goto("t1", "https://app.local/reports/page-2");
        }),
    );

    backend.on_click(
        "t1",
        "log_btn",
        Arc::new(|b, _| {
            b.emit_console(
                "t1",
                ConsoleEvent {
                    level: "warn".to_owned(),
                    text: "sync warning emitted".to_owned(),
                    source_url: Some("https://app.local/app.js".to_owned()),
                    line: Some(42),
                    timestamp_ms: 30,
                },
            );
            b.emit_dialog(
                "t1",
                DialogEvent {
                    dialog_type: "confirm".to_owned(),
                    message: "Proceed with export?".to_owned(),
                    default_prompt: None,
                    timestamp_ms: 31,
                },
            );
        }),
    );

    // 1. Synchronous expect_download
    let dl_loc = Locator::parse(r#"role=button[name="Export CSV"]"#).unwrap();
    let (_, dl) = expect_download(&mut backend, "t1", &fast_wait_opts(200), &cancel, |b| {
        ActionabilityEngine::click(b, "t1", &dl_loc, &fast_action_opts(200), &cancel)
    })
    .unwrap();
    assert_eq!(dl.suggested_filename, "q4.csv");
    assert_eq!(dl.bytes_total, 4096);

    // 2. Synchronous expect_popup
    let pop_loc = Locator::parse(r#"role=button[name="Open Preview"]"#).unwrap();
    let (_, pop) = expect_popup(&mut backend, "t1", &fast_wait_opts(200), &cancel, |b| {
        ActionabilityEngine::click(b, "t1", &pop_loc, &fast_action_opts(200), &cancel)
    })
    .unwrap();
    assert_eq!(pop.popup_tab_id, "popup_1");
    assert_eq!(pop.url, "https://app.local/preview");

    // 3. Synchronous expect_response(url_glob)
    let api_loc = Locator::parse(r#"role=button[name="Refresh Data"]"#).unwrap();
    let api_pat = UrlPattern::parse("**/api/*/summary").unwrap();
    let (_, resp) = expect_response(
        &mut backend,
        "t1",
        &api_pat,
        &fast_wait_opts(200),
        &cancel,
        |b| ActionabilityEngine::click(b, "t1", &api_loc, &fast_action_opts(200), &cancel),
    )
    .unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.url, "https://app.local/api/v2/summary");

    // 4. Synchronous expect_console + expect_dialog
    let log_loc = Locator::parse(r#"role=button[name="Log & Alert"]"#).unwrap();
    let (_, console) = expect_console(
        &mut backend,
        "t1",
        Some("warn"),
        &fast_wait_opts(200),
        &cancel,
        |b| ActionabilityEngine::click(b, "t1", &log_loc, &fast_action_opts(200), &cancel),
    )
    .unwrap();
    assert_eq!(console.text, "sync warning emitted");

    let (_, dialog) = expect_dialog(&mut backend, "t1", &fast_wait_opts(200), &cancel, |b| {
        ActionabilityEngine::click(b, "t1", &log_loc, &fast_action_opts(200), &cancel)
    })
    .unwrap();
    assert_eq!(dialog.dialog_type, "confirm");

    // 5. Synchronous expect_navigation + wait_for_url
    let nav_loc = Locator::parse(r#"role=button[name="Next Page"]"#).unwrap();
    let nav_pat = UrlPattern::parse("**/reports/page-2").unwrap();
    let (_, nav) = expect_navigation(
        &mut backend,
        "t1",
        &nav_pat,
        &fast_wait_opts(200),
        &cancel,
        |b| ActionabilityEngine::click(b, "t1", &nav_loc, &fast_action_opts(200), &cancel),
    )
    .unwrap();
    assert_eq!(nav.url, "https://app.local/reports/page-2");
    assert_eq!(
        wait_for_url(&mut backend, "t1", &nav_pat, &fast_wait_opts(50), &cancel).unwrap(),
        "https://app.local/reports/page-2"
    );
}

// =============================================================================
// 4. End-to-End Playwright-Shaped Lua 5.4 Workflows
// =============================================================================

#[test]
fn lua_e2e_form_rerender_popup_download_and_read_markdown() {
    let mut page = FakePage::new("t12", "https://docs.local/review", "Quarterly Review").with_html(
        r#"<!doctype html>
            <html>
              <head><title>Quarterly Review</title></head>
              <body>
                <article>
                  <h1>Quarterly Review Report</h1>
                  <p>Omasium automation runs in pure Rust with Lua 5.4 workflows.</p>
                  <p>Every action checks 5-step actionability before input dispatch.</p>
                </article>
              </body>
            </html>"#,
    );
    page.add_element(
        FakeElement::new("reviewer_input_v1", "input", "textbox")
            .with_label("Reviewer")
            .with_placeholder("Enter reviewer"),
    );
    page.add_element(
        FakeElement::new("approve_cb_v1", "input", "checkbox")
            .with_name("Confirm Accuracy")
            .with_checked(false),
    );
    page.add_element(
        FakeElement::new("rerender_btn", "button", "button").with_name("Refresh Form"),
    );
    page.add_element(
        FakeElement::new("open_popup_btn", "button", "button").with_name("Open Signoff Popup"),
    );
    page.add_element(
        FakeElement::new("download_btn", "button", "button").with_name("Download Report"),
    );

    let mut raw_backend = FakePageBackend::with_page(page);

    // Clicking "Refresh Form" rerenders the form (bumps document_revision, replacing input node ID).
    raw_backend.on_click(
        "t12",
        "rerender_btn",
        Arc::new(|b, _| {
            if let Some(p) = b.page_mut("t12") {
                p.bump_revision();
                if let Some(el) = p.element_mut("reviewer_input_v1") {
                    el.node_id = "reviewer_input_v2".to_owned();
                }
            }
        }),
    );

    // Clicking "Open Signoff Popup" spawns a live popup page synchronously.
    raw_backend.on_click(
        "t12",
        "open_popup_btn",
        Arc::new(|b, _| {
            let mut pop = FakePage::new("popup_signoff", "https://docs.local/signoff", "Signoff");
            pop.add_element(
                FakeElement::new("pop_confirm", "button", "button")
                    .with_name("Sign Off")
                    .with_text("Sign Off"),
            );
            b.spawn_popup("t12", pop);
        }),
    );

    // Clicking "Download Report" emits a download event synchronously.
    raw_backend.on_click(
        "t12",
        "download_btn",
        Arc::new(|b, _| {
            b.emit_download(
                "t12",
                DownloadEvent {
                    download_id: "dl_rep_99".to_owned(),
                    url: "https://docs.local/export/review.pdf".to_owned(),
                    suggested_filename: "review-2026.pdf".to_owned(),
                    path: Some("/tmp/review-2026.pdf".to_owned()),
                    bytes_total: 128_000,
                    mime_type: Some("application/pdf".to_owned()),
                    state: "completed".to_owned(),
                    timestamp_ms: 55,
                },
            );
        }),
    );

    let backend = Arc::new(Mutex::new(raw_backend));
    let (broker, owner_caller) = make_owner_broker();
    let authority = SessionAuthority::owner(owner_caller);

    let script = r#"
        local page = omasium.tab("current")
        local snap_before = page:snapshot()
        local first_ref = snap_before.nodes[1].ref

        -- Trigger a form rerender (bumps document revision), then confirm old @eN ref is rejected!
        page:get_by_role("button", { name = "Refresh Form" }):click()
        local stale_ok, stale_err = pcall(function()
            page:locator(first_ref):fill("should fail")
        end)

        -- Re-locate by semantic Playwright label & role after rerender:
        page:get_by_label("Reviewer"):fill("Ada Lovelace")
        page:get_by_role("checkbox", { name = "Confirm Accuracy" }):check()

        -- Race-free popup waiter + interaction inside popup page:
        local popup = page:expect_popup(function()
            page:get_by_role("button", { name = "Open Signoff Popup" }):click()
        end)
        popup:get_by_role("button", { name = "Sign Off" }):click()

        -- Race-free download waiter:
        local dl = page:expect_download(function()
            page:get_by_role("button", { name = "Download Report" }):click()
        end)

        -- Extract canonical GFM Markdown via omasium-extract + capture screenshot:
        local md = page:read_markdown({ mode = "article" })
        local shot = page:screenshot({ full_page = false })

        -- Also invoke an authorized broker action from the same Lua workflow:
        local wins = omasium.call("window.list", {})

        return {
            stale_ref_rejected = (not stale_ok),
            stale_err_has_revision = (string.find(tostring(stale_err), "stale snapshot ref") ~= nil),
            reviewer = page:get_by_label("Reviewer"):text_content(),
            popup_url = popup:url(),
            popup_tab_id = popup:tab_id(),
            download_filename = dl.suggested_filename,
            download_bytes = dl.bytes_total,
            markdown_has_heading = (string.find(md.markdown, "Quarterly Review Report") ~= nil),
            word_count = md.word_count,
            screenshot_mime = shot.mime_type,
            window_count = #wins.windows,
            rev_after = page:document_revision(),
        }
    "#;

    let res = run_lua_workflow(
        script,
        LuaWorkflowConfig {
            bound_tab_id: Some("t12".to_owned()),
            ..LuaWorkflowConfig::default()
        },
        backend.clone(),
        Some(broker as Arc<Mutex<dyn BrokerDispatcher>>),
        authority,
        CancelToken::new(),
    )
    .expect("e2e Lua workflow should succeed");

    assert_eq!(res.value["stale_ref_rejected"], json!(true));
    assert_eq!(res.value["stale_err_has_revision"], json!(true));
    assert_eq!(res.value["reviewer"], json!("Ada Lovelace"));
    assert_eq!(res.value["popup_url"], json!("https://docs.local/signoff"));
    assert_eq!(res.value["popup_tab_id"], json!("popup_signoff"));
    assert_eq!(res.value["download_filename"], json!("review-2026.pdf"));
    assert_eq!(res.value["download_bytes"], json!(128_000));
    assert_eq!(res.value["markdown_has_heading"], json!(true));
    assert!(res.value["word_count"].as_u64().unwrap() > 10);
    assert_eq!(res.value["screenshot_mime"], json!("image/png"));
    assert!(res.value["window_count"].as_u64().unwrap() >= 1);
    assert_eq!(res.value["rev_after"], json!(2));

    // Verify trace captured actions & screenshot cleanly.
    assert!(!res.trace.actions.is_empty());
    assert_eq!(res.trace.screenshots.len(), 1);
}

#[test]
fn lua_network_route_fulfill_abort_and_continue_with_expect_response() {
    let mut page = FakePage::new("t_net", "https://shop.local/", "Shop");
    // Upstream echoes back the effective URL and custom injected header so `continue` is verifiable.
    page.set_upstream(Arc::new(|req| {
        let injected = req
            .headers
            .get("x-injected")
            .cloned()
            .unwrap_or_else(|| "missing".to_owned());
        NetworkResponse {
            request_id: req.request_id.clone(),
            url: req.url.clone(),
            status: 202,
            headers: BTreeMap::from([("x-upstream-seen".to_owned(), injected)]),
            body: format!(r#"{{"url":"{}"}}"#, req.url).into_bytes(),
            timing_ms: 4,
            from_route: false,
            aborted_reason: None,
            timestamp_ms: req.timestamp_ms,
        }
    }));

    let backend = Arc::new(Mutex::new(FakePageBackend::with_page(page)));
    let (_broker, owner_caller) = make_owner_broker();
    let authority = SessionAuthority::owner(owner_caller);

    let script = r#"
        local page = omasium.tab("t_net")

        -- 1. Fulfill mock API response
        page:route("**/api/items", function(route, req)
            route:fulfill({
                status = 200,
                content_type = "application/json",
                headers = { ["x-mock-source"] = "lua-route" },
                body = '{"items":["alpha","beta"]}'
            })
        end)

        -- 2. Abort analytics/tracker requests
        page:route("**/telemetry/**", function(route, req)
            route:abort("blocked_by_client")
        end)

        -- 3. Continue with overridden headers & rewritten URL
        page:route("**/api/passthrough", function(route, req)
            route:continue({
                url = "https://shop.local/api/rewritten",
                headers = { ["x-injected"] = "from-lua" }
            })
        end)

        -- Race-free expect_response catching the fulfilled mock:
        local mock_resp = page:expect_response("**/api/items", function()
            page:fetch("https://shop.local/api/items")
        end)

        local aborted_resp = page:fetch("https://shop.local/telemetry/beacon")
        local cont_resp = page:fetch("https://shop.local/api/passthrough")

        return {
            mock_status = mock_resp.status,
            mock_body = mock_resp.body,
            mock_header = mock_resp.headers["x-mock-source"],
            mock_from_route = mock_resp.from_route,
            abort_status = aborted_resp.status,
            abort_reason = aborted_resp.aborted_reason,
            cont_status = cont_resp.status,
            cont_url = cont_resp.url,
            cont_seen = cont_resp.headers["x-upstream-seen"],
        }
    "#;

    let res = run_lua_workflow(
        script,
        LuaWorkflowConfig::default(),
        backend,
        None,
        authority,
        CancelToken::new(),
    )
    .expect("Lua route workflow should succeed");

    assert_eq!(res.value["mock_status"], json!(200));
    assert_eq!(
        res.value["mock_body"],
        json!(r#"{"items":["alpha","beta"]}"#)
    );
    assert_eq!(res.value["mock_header"], json!("lua-route"));
    assert_eq!(res.value["mock_from_route"], json!(true));
    assert_eq!(res.value["abort_status"], json!(0));
    assert_eq!(res.value["abort_reason"], json!("blocked_by_client"));
    assert_eq!(res.value["cont_status"], json!(202));
    assert_eq!(
        res.value["cont_url"],
        json!("https://shop.local/api/rewritten")
    );
    assert_eq!(res.value["cont_seen"], json!("from-lua"));
}

#[test]
fn lua_authority_enforcement_dev_eval_notes_vault_and_private_windows() {
    let mut raw_backend = FakePageBackend::new();
    raw_backend.insert_page(
        FakePage::new("main_tab", "https://bank.local/", "Main Tab"),
        true,
    );
    raw_backend.insert_page(
        FakePage::new("priv_tab", "https://secret.local/", "Private Tab").as_private(),
        false,
    );
    let mut dev_page = FakePage::new("dev_tab", "http://127.0.0.1:4000/", "Dev App")
        .as_disposable_dev_profile("dev-e2e-tmp");
    dev_page.set_eval_result("window.__harness()", json!({"ready": true, "version": 42}));
    raw_backend.insert_page(dev_page, false);

    let backend = Arc::new(Mutex::new(raw_backend));
    let (ext_broker, ext_caller) = make_external_broker();
    let (owner_broker, owner_caller) = make_owner_broker();

    // 1. Even Owner on Main profile is STRICTLY DENIED `page:eval`!
    let err = run_lua_workflow(
        r#"return omasium.tab("main_tab"):eval("1 + 1")"#,
        LuaWorkflowConfig::default(),
        backend.clone(),
        Some(owner_broker.clone() as Arc<Mutex<dyn BrokerDispatcher>>),
        SessionAuthority::owner(owner_caller.clone()),
        CancelToken::new(),
    )
    .unwrap_err();
    assert!(matches!(err, AutomationError::DevEvalDenied(_)));

    // 2. External client with Look + Act grant is STRICTLY DENIED `page:eval` even on dev_tab!
    let err = run_lua_workflow(
        r#"return omasium.tab("dev_tab"):eval("1 + 1")"#,
        LuaWorkflowConfig::default(),
        backend.clone(),
        Some(ext_broker.clone() as Arc<Mutex<dyn BrokerDispatcher>>),
        SessionAuthority::approved_external_act(ext_caller.clone()),
        CancelToken::new(),
    )
    .unwrap_err();
    assert!(matches!(err, AutomationError::DevEvalDenied(_)));

    // 3. `DevEvalGrant` can NEVER be constructed for `Main` or `Private`!
    assert!(matches!(
        DevEvalGrant::try_new("g1", "p1", "Main"),
        Err(AutomationError::DevEvalDenied(_))
    ));
    assert!(matches!(
        DevEvalGrant::try_new("g2", "p2", "Private"),
        Err(AutomationError::DevEvalDenied(_))
    ));

    // 4. With explicit disposable dev-profile grant:
    //    - `page:eval` on `main_tab` is STILL DENIED!
    //    - `page:eval` on `priv_tab` is STILL DENIED!
    //    - `page:eval` on `dev_tab` SUCCEEDS!
    let dev_grant = DevEvalGrant::try_new("dev_g1", "prof_dev_1", "dev-e2e-tmp").unwrap();
    let dev_auth = SessionAuthority::owner(owner_caller).with_dev_eval(dev_grant);

    let err_main = run_lua_workflow(
        r#"return omasium.tab("main_tab"):eval("1 + 1")"#,
        LuaWorkflowConfig::default(),
        backend.clone(),
        Some(owner_broker.clone() as Arc<Mutex<dyn BrokerDispatcher>>),
        dev_auth.clone(),
        CancelToken::new(),
    )
    .unwrap_err();
    assert!(matches!(err_main, AutomationError::DevEvalDenied(_)));

    let err_priv = run_lua_workflow(
        r#"return omasium.tab("priv_tab"):eval("1 + 1")"#,
        LuaWorkflowConfig::default(),
        backend.clone(),
        Some(owner_broker.clone() as Arc<Mutex<dyn BrokerDispatcher>>),
        dev_auth.clone(),
        CancelToken::new(),
    )
    .unwrap_err();
    assert!(matches!(err_priv, AutomationError::DevEvalDenied(_)));

    let ok_dev = run_lua_workflow(
        r#"return omasium.tab("dev_tab"):eval("window.__harness()")"#,
        LuaWorkflowConfig::default(),
        backend.clone(),
        Some(owner_broker as Arc<Mutex<dyn BrokerDispatcher>>),
        dev_auth,
        CancelToken::new(),
    )
    .expect("explicit DevEval grant on disposable dev profile should succeed");
    assert_eq!(ok_dev.value, json!({"ready": true, "version": 42}));

    // 5. External client calling `note.*`, `notes.*`, `vault.*`, `setup.vault`, `auth.*`, `ext.*`
    //    or accessing Private windows from Lua is STRICTLY REJECTED!
    let ext_auth = SessionAuthority::approved_external_act(ext_caller);
    for forbidden_action in [
        "note.read",
        "notes.list",
        "vault.unlock",
        "setup.vault",
        "auth.passkey_check",
        "ext.list",
    ] {
        let script = format!(r#"return omasium.call("{forbidden_action}", {{}})"#);
        let err = run_lua_workflow(
            &script,
            LuaWorkflowConfig::default(),
            backend.clone(),
            Some(ext_broker.clone() as Arc<Mutex<dyn BrokerDispatcher>>),
            ext_auth.clone(),
            CancelToken::new(),
        )
        .unwrap_err();
        assert!(
            matches!(err, AutomationError::PermissionDenied { .. }),
            "expected PermissionDenied for {forbidden_action}, got {err:?}"
        );
    }

    let priv_err = run_lua_workflow(
        r#"return omasium.tab("priv_tab"):url()"#,
        LuaWorkflowConfig::default(),
        backend,
        Some(ext_broker as Arc<Mutex<dyn BrokerDispatcher>>),
        ext_auth,
        CancelToken::new(),
    )
    .unwrap_err();
    assert_eq!(priv_err, AutomationError::PrivateWindowForbidden);
}

#[test]
fn lua_sandbox_blocks_unsafe_globals_bytecode_and_instruction_bombs() {
    let backend = Arc::new(Mutex::new(FakePageBackend::with_page(FakePage::new(
        "t1",
        "https://example.com/",
        "Ex",
    ))));
    let (_broker, owner_caller) = make_owner_broker();
    let auth = SessionAuthority::owner(owner_caller);

    // Unsafe globals stripped (`os.execute`, `io.open`, `debug.getinfo`, `loadfile`).
    for snippet in [
        r#"return os.execute("id")"#,
        r#"return io.open("/etc/passwd", "r")"#,
        r#"return debug.getinfo(1)"#,
        r#"return loadfile("/etc/passwd")"#,
    ] {
        let err = run_lua_workflow(
            snippet,
            LuaWorkflowConfig::default(),
            backend.clone(),
            None,
            auth.clone(),
            CancelToken::new(),
        )
        .unwrap_err();
        assert!(
            matches!(err, AutomationError::LuaSandboxViolation(_)),
            "expected LuaSandboxViolation for `{snippet}`, got {err:?}"
        );
    }

    // Binary Lua bytecode chunk rejected by ChunkMode::Text.
    let err = run_lua_workflow(
        "\x1bLua\x54\x00",
        LuaWorkflowConfig::default(),
        backend.clone(),
        None,
        auth.clone(),
        CancelToken::new(),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        AutomationError::LuaSyntax(_) | AutomationError::LuaRuntime(_)
    ));

    // Tight infinite loop halted by instruction budget.
    let cfg = LuaWorkflowConfig {
        limits: LuaWorkflowLimits {
            max_instructions: 10_000,
            hook_step: 200,
            ..LuaWorkflowLimits::default()
        },
        ..LuaWorkflowConfig::default()
    };
    let err = run_lua_workflow(
        "local x = 0; while true do x = x + 1 end",
        cfg,
        backend,
        None,
        auth,
        CancelToken::new(),
    )
    .unwrap_err();
    assert!(matches!(err, AutomationError::LuaResourceLimit(_)));
}

#[test]
fn mid_flight_human_takeover_interrupts_lua_loop_with_zero_post_takeover_side_effects() {
    let mut page = FakePage::new("t1", "https://app.local/batch", "Batch");
    page.add_element(
        FakeElement::new("danger_btn", "button", "button").with_name("Confirm Charge"),
    );
    let backend = Arc::new(Mutex::new(FakePageBackend::with_page(page)));
    let (_broker, owner_caller) = make_owner_broker();
    let auth = SessionAuthority::owner(owner_caller);

    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        cancel_trigger.trigger_takeover();
    });

    // Lua spins waiting until takeover interrupts it BEFORE reaching the final click!
    let script = r#"
        local page = omasium.tab("t1")
        local n = 0
        for i = 1, 50000000 do
            n = n + i
        end
        page:get_by_role("button", { name = "Confirm Charge" }):click()
        return { clicked = true, n = n }
    "#;

    let cfg = LuaWorkflowConfig {
        limits: LuaWorkflowLimits {
            max_instructions: 500_000_000,
            hook_step: 200,
            wall_timeout_ms: 5_000,
            ..LuaWorkflowLimits::default()
        },
        ..LuaWorkflowConfig::default()
    };

    let err = run_lua_workflow(script, cfg, backend.clone(), None, auth, cancel).unwrap_err();
    handle.join().unwrap();

    assert_eq!(
        err,
        AutomationError::Cancelled {
            reason: CancelReason::HumanTakeover,
        }
    );
    // ZERO post-takeover side effects!
    assert!(backend.lock().unwrap().recorded_actions().is_empty());
}

#[test]
fn workflow_registry_discovers_user_lua_commands() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("review_queue.lua"),
        "--- @summary Open and triage pending review PRs\nreturn {}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("triage-tabs.lua"),
        "-- Group research tabs into a folder\nreturn {}\n",
    )
    .unwrap();
    fs::write(dir.path().join("README.md"), "# ignored").unwrap();

    // Direct Rust discovery check.
    let entries = discover_workflows(dir.path()).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].id, "user.review_queue");
    assert_eq!(entries[0].summary, "Open and triage pending review PRs");
    assert_eq!(entries[1].id, "user.triage-tabs");
    assert_eq!(entries[1].summary, "Group research tabs into a folder");

    // Lua `omasium.workflow_registry(dir)` check.
    let backend = Arc::new(Mutex::new(FakePageBackend::with_page(FakePage::new(
        "t1",
        "https://example.com/",
        "Ex",
    ))));
    let (_broker, owner_caller) = make_owner_broker();
    let script = format!(
        r#"
        local list = omasium.workflow_registry({:?})
        return {{ count = #list, first_id = list[1].id, second_id = list[2].id }}
        "#,
        dir.path().to_string_lossy()
    );
    let res = run_lua_workflow(
        &script,
        LuaWorkflowConfig::default(),
        backend,
        None,
        SessionAuthority::owner(owner_caller),
        CancelToken::new(),
    )
    .unwrap();
    assert_eq!(res.value["count"], json!(2));
    assert_eq!(res.value["first_id"], json!("user.review_queue"));
    assert_eq!(res.value["second_id"], json!("user.triage-tabs"));
}

// =============================================================================
// 5. Gated Dev-Profile CDP Guard & TraceRecorder Sensitive-Header Redaction
// =============================================================================

#[test]
fn dev_cdp_guard_rejects_main_private_public_bind_and_enforces_revocation_lifecycle() {
    let mut guard = DevCdpGuard::new();
    let tmp = tempfile::tempdir().unwrap();
    let dev_profile = DevProfileKind::DisposableDev {
        profile_id: "prof_dev_01".to_owned(),
        name: "dev-playwright".to_owned(),
        temp_root: tmp.path().to_path_buf(),
    };
    let unix_0600 = CdpBindTransport::UnixSocket {
        path: tmp.path().join("dev-cdp.sock"),
        file_mode: 0o600,
    };

    // 1. Refuses Main profile!
    assert!(matches!(
        guard.open_session(DevProfileKind::Main, unix_0600.clone(), true, 1000, 60_000),
        Err(DevCdpError::DisposableDevProfileRequired { .. })
    ));

    // 2. Refuses ordinary persistent human profile!
    assert!(matches!(
        guard.open_session(
            DevProfileKind::PersistentHuman {
                name: "Studio".to_owned(),
            },
            unix_0600.clone(),
            true,
            1000,
            60_000,
        ),
        Err(DevCdpError::DisposableDevProfileRequired { .. })
    ));

    // 3. Refuses Private windows!
    assert!(matches!(
        guard.open_session(
            DevProfileKind::Private,
            unix_0600.clone(),
            true,
            1000,
            60_000
        ),
        Err(DevCdpError::DisposableDevProfileRequired { .. })
    ));

    // 4. Refuses missing explicit dev grant!
    assert_eq!(
        guard
            .open_session(dev_profile.clone(), unix_0600.clone(), false, 1000, 60_000)
            .unwrap_err(),
        DevCdpError::ExplicitDevGrantRequired
    );

    // 5. Refuses public `0.0.0.0` bind and LAN IP!
    assert!(matches!(
        guard.open_session(
            dev_profile.clone(),
            CdpBindTransport::LoopbackTcp {
                addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9222),
                require_bearer_token: true,
            },
            true,
            1000,
            60_000,
        ),
        Err(DevCdpError::InsecureBindAddress { .. })
    ));

    // 6. Refuses unauthenticated loopback TCP!
    assert_eq!(
        guard
            .open_session(
                dev_profile.clone(),
                CdpBindTransport::LoopbackTcp {
                    addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                    require_bearer_token: false,
                },
                true,
                1000,
                60_000,
            )
            .unwrap_err(),
        DevCdpError::UnauthenticatedTcpForbidden
    );

    // 7. Refuses loose Unix socket permissions (must be strictly 0600)!
    assert_eq!(
        guard
            .open_session(
                dev_profile.clone(),
                CdpBindTransport::UnixSocket {
                    path: PathBuf::from("/tmp/bad.sock"),
                    file_mode: 0o644,
                },
                true,
                1000,
                60_000,
            )
            .unwrap_err(),
        DevCdpError::InsecureSocketPermissions { mode: 0o644 }
    );

    // 8. Clean disposable dev-profile lifecycle with loopback + constant-time bearer token!
    let handle = guard
        .open_session(
            dev_profile,
            CdpBindTransport::LoopbackTcp {
                addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                require_bearer_token: true,
            },
            true,
            1_000,
            60_000,
        )
        .expect("disposable dev profile with authenticated loopback must succeed");
    assert_eq!(guard.active_count(), 1);
    // Debug formatting NEVER exposes the raw secret token!
    assert!(!format!("{:?}", handle.bearer_token).contains(handle.bearer_token.as_str()));

    // Constant-time auth succeeds with real token and rejects forged token.
    guard
        .authenticate(&handle.spec.session_id, handle.bearer_token.as_str(), 2_000)
        .expect("valid bearer token authenticates");
    assert_eq!(
        guard
            .authenticate(&handle.spec.session_id, "omcdp_forged", 2_000)
            .unwrap_err(),
        DevCdpError::InvalidToken
    );

    // Revocation IMMEDIATELY invalidates token, signals CancelToken, and marks torn down!
    assert!(guard.revoke(&handle.spec.session_id));
    assert_eq!(guard.active_count(), 0);
    assert_eq!(handle.cancel.reason(), Some(CancelReason::SessionRevoked));
    assert_eq!(
        guard.session_state(&handle.spec.session_id),
        Some((DevCdpSessionState::Revoked, true))
    );
    assert!(matches!(
        guard.authenticate(&handle.spec.session_id, handle.bearer_token.as_str(), 2_001),
        Err(DevCdpError::SessionRevoked { .. })
    ));
}

#[test]
fn trace_recorder_redacts_sensitive_headers_cookies_and_url_tokens_by_default() {
    let mut recorder = TraceRecorder::new("trace_sess_1", 1_000);
    assert!(recorder.redact_sensitive());

    let req = NetworkRequest {
        request_id: "req_auth_1".to_owned(),
        method: "POST".to_owned(),
        url: "https://alice:supersecret@api.example.com/v1/charge?api_key=sk_live_999&item=book"
            .to_owned(),
        headers: BTreeMap::from([
            (
                "Authorization".to_owned(),
                "Bearer top_secret_jwt".to_owned(),
            ),
            ("Cookie".to_owned(), "session_id=abc123xyz".to_owned()),
            ("X-Api-Key".to_owned(), "key-secret-42".to_owned()),
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("X-Request-Id".to_owned(), "corr-77".to_owned()),
        ]),
        post_data: None,
        resource_type: "fetch".to_owned(),
        frame_id: "main".to_owned(),
        timestamp_ms: 1_050,
    };
    let resp = NetworkResponse {
        request_id: "req_auth_1".to_owned(),
        url: req.url.clone(),
        status: 200,
        headers: BTreeMap::from([
            (
                "Set-Cookie".to_owned(),
                "sid=fresh_cookie; HttpOnly".to_owned(),
            ),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ]),
        body: br#"{"ok":true}"#.to_vec(),
        timing_ms: 12,
        from_route: false,
        aborted_reason: None,
        timestamp_ms: 1_062,
    };

    recorder.record_network("t1", &req, &resp, None);
    recorder.record_console(
        "t1",
        &ConsoleEvent {
            level: "info".to_owned(),
            text: "checkout complete".to_owned(),
            source_url: Some("https://api.example.com/app.js?token=leak_me".to_owned()),
            line: Some(12),
            timestamp_ms: 1_070,
        },
    );
    recorder.record_pageerror(
        "t1",
        &PageErrorEvent {
            message: "ReferenceError: foo is not defined".to_owned(),
            stack: None,
            url: None,
            timestamp_ms: 1_075,
        },
    );

    let mut fake =
        FakePageBackend::with_page(FakePage::new("t1", "https://api.example.com", "API"));
    let shot = fake
        .capture_screenshot("t1", &ScreenshotOptions::default())
        .unwrap();
    recorder.record_screenshot("t1", &shot, 1_080);

    let out_dir = tempfile::tempdir().unwrap();
    let bundle = recorder.write_bundle(out_dir.path()).unwrap();
    let jsonl = fs::read_to_string(out_dir.path().join("trace.jsonl")).unwrap();
    let json_pretty = fs::read_to_string(out_dir.path().join("trace.json")).unwrap();

    // Zero secret material leaks into either trace.jsonl or trace.json!
    for secret in [
        "top_secret_jwt",
        "abc123xyz",
        "key-secret-42",
        "fresh_cookie",
        "sk_live_999",
        "supersecret",
        "leak_me",
    ] {
        assert!(
            !jsonl.contains(secret),
            "secret '{secret}' leaked into trace.jsonl"
        );
        assert!(
            !json_pretty.contains(secret),
            "secret '{secret}' leaked into trace.json"
        );
    }

    // Sensitive headers are explicitly replaced with REDACTED_PLACEHOLDER; safe headers remain!
    assert_eq!(
        bundle.network[0]
            .request_headers
            .get("Authorization")
            .map(String::as_str),
        Some(REDACTED_PLACEHOLDER)
    );
    assert_eq!(
        bundle.network[0]
            .request_headers
            .get("Cookie")
            .map(String::as_str),
        Some(REDACTED_PLACEHOLDER)
    );
    assert_eq!(
        bundle.network[0]
            .response_headers
            .get("Set-Cookie")
            .map(String::as_str),
        Some(REDACTED_PLACEHOLDER)
    );
    assert_eq!(
        bundle.network[0]
            .request_headers
            .get("X-Request-Id")
            .map(String::as_str),
        Some("corr-77")
    );
    assert!(bundle.network[0].url.contains("item=book"));

    // Screenshot artifact file written cleanly alongside trace files.
    let shot_file = bundle.screenshots[0].artifact_file.as_ref().unwrap();
    assert!(out_dir.path().join(shot_file).is_file());

    // Live PageEvent JSONL serialization also redacts sensitive headers by default.
    let evt_jsonl = PageEvent::Request(omasium_automation::RequestEvent {
        request_id: req.request_id,
        method: req.method,
        url: req.url,
        headers: req.headers,
        resource_type: req.resource_type,
        timestamp_ms: req.timestamp_ms,
    })
    .to_jsonl(true)
    .unwrap();
    assert!(!evt_jsonl.contains("top_secret_jwt"));
    assert!(evt_jsonl.contains(REDACTED_PLACEHOLDER));
}

#[test]
fn route_registry_lifo_precedence_and_glob_regex_patterns() {
    let glob = UrlPattern::parse("**/static/*.{png,jpg}").unwrap();
    assert!(glob.matches("https://cdn.example.com/a/b/static/hero.png"));
    assert!(glob.matches("https://cdn.example.com/static/icon.jpg"));
    assert!(!glob.matches("https://cdn.example.com/static/script.js"));

    let re = UrlPattern::parse(r"regex:^https://api\.example\.com/v[0-9]+/users$").unwrap();
    assert!(re.matches("https://api.example.com/v2/users"));
    assert!(!re.matches("https://api.example.com/v2/posts"));

    let mut page = FakePage::new("t1", "https://example.com/", "Ex");
    let _r1 = page.routes.add_route(
        UrlPattern::parse("**/api/**").unwrap(),
        RouteHandler::Static(RouteAction::fulfill_text(200, "text/plain", "older")),
    );
    let _r2 = page.routes.add_route(
        UrlPattern::parse("**/api/special").unwrap(),
        RouteHandler::Static(RouteAction::abort(AbortReason::AccessDenied)),
    );
    let mut backend = FakePageBackend::with_page(page);

    let resp = backend
        .dispatch_network_request(
            "t1",
            NetworkRequest {
                request_id: "r_lifo".to_owned(),
                method: "GET".to_owned(),
                url: "https://example.com/api/special".to_owned(),
                headers: BTreeMap::new(),
                post_data: None,
                resource_type: "fetch".to_owned(),
                frame_id: "main".to_owned(),
                timestamp_ms: 0,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(resp.aborted_reason, Some(AbortReason::AccessDenied));
}

#[test]
fn actionability_endless_animation_times_out_stable_and_never_repeats_submission() {
    let cancel = CancelToken::new();

    // 1. Element oscillating between two positions every frame never achieves 2 consecutive
    //    identical frames -> times out with ActionabilityCheck::Stable.
    struct OscillatingBackend {
        inner: FakePageBackend,
    }
    impl PageBackend for OscillatingBackend {
        fn current_tab_id(&self) -> Option<String> {
            self.inner.current_tab_id()
        }
        fn tab_meta(&self, tab_id: &str) -> Result<omasium_automation::TabMeta, AutomationError> {
            self.inner.tab_meta(tab_id)
        }
        fn open_tab(&mut self, url: &str) -> Result<String, AutomationError> {
            self.inner.open_tab(url)
        }
        fn goto(
            &mut self,
            tab_id: &str,
            url: &str,
        ) -> Result<omasium_automation::NavigationResult, AutomationError> {
            self.inner.goto(tab_id, url)
        }
        fn page_html(&self, tab_id: &str) -> Result<String, AutomationError> {
            self.inner.page_html(tab_id)
        }
        fn snapshot(
            &mut self,
            tab_id: &str,
        ) -> Result<omasium_automation::AriaSnapshot, AutomationError> {
            self.inner.snapshot(tab_id)
        }
        fn resolve_locator(
            &mut self,
            tab_id: &str,
            locator: &Locator,
        ) -> Result<Vec<omasium_automation::ElementProbe>, AutomationError> {
            self.inner.resolve_locator(tab_id, locator)
        }
        fn advance_frame(&mut self, tab_id: &str) {
            self.inner.advance_frame(tab_id);
            if let Some(p) = self.inner.page_mut(tab_id) {
                let y = if p.frame_tick % 2 == 0 { 10.0 } else { 40.0 };
                if let Some(el) = p.element_mut("jitter_btn") {
                    el.bounding_box = BoundingBox::new(10.0, y, 120.0, 36.0);
                }
            }
        }
        fn hit_test(&self, tab_id: &str, frame_id: &str, x: f64, y: f64) -> Option<String> {
            self.inner.hit_test(tab_id, frame_id, x, y)
        }
        fn is_descendant_or_self(
            &self,
            tab_id: &str,
            frame_id: &str,
            ancestor_id: &str,
            candidate_id: &str,
        ) -> bool {
            self.inner
                .is_descendant_or_self(tab_id, frame_id, ancestor_id, candidate_id)
        }
        fn dispatch_click(
            &mut self,
            target: &omasium_automation::ActionTarget,
        ) -> Result<(), AutomationError> {
            self.inner.dispatch_click(target)
        }
        fn dispatch_fill(
            &mut self,
            target: &omasium_automation::ActionTarget,
            value: &str,
        ) -> Result<(), AutomationError> {
            self.inner.dispatch_fill(target, value)
        }
        fn dispatch_type(
            &mut self,
            target: &omasium_automation::ActionTarget,
            text: &str,
        ) -> Result<(), AutomationError> {
            self.inner.dispatch_type(target, text)
        }
        fn dispatch_press(
            &mut self,
            target: &omasium_automation::ActionTarget,
            key: &str,
        ) -> Result<(), AutomationError> {
            self.inner.dispatch_press(target, key)
        }
        fn dispatch_set_checked(
            &mut self,
            target: &omasium_automation::ActionTarget,
            checked: bool,
        ) -> Result<(), AutomationError> {
            self.inner.dispatch_set_checked(target, checked)
        }
        fn dispatch_hover(
            &mut self,
            target: &omasium_automation::ActionTarget,
        ) -> Result<(), AutomationError> {
            self.inner.dispatch_hover(target)
        }
        fn dispatch_focus(
            &mut self,
            target: &omasium_automation::ActionTarget,
        ) -> Result<(), AutomationError> {
            self.inner.dispatch_focus(target)
        }
        fn read_text_content(
            &self,
            target: &omasium_automation::ActionTarget,
        ) -> Result<Option<String>, AutomationError> {
            self.inner.read_text_content(target)
        }
        fn capture_screenshot(
            &mut self,
            tab_id: &str,
            opts: &ScreenshotOptions,
        ) -> Result<omasium_automation::ScreenshotArtifact, AutomationError> {
            self.inner.capture_screenshot(tab_id, opts)
        }
        fn eval_js(
            &mut self,
            tab_id: &str,
            script: &str,
        ) -> Result<serde_json::Value, AutomationError> {
            self.inner.eval_js(tab_id, script)
        }
        fn subscribe_events(
            &mut self,
            tab_id: &str,
        ) -> Result<omasium_automation::EventSubscriptionId, AutomationError> {
            self.inner.subscribe_events(tab_id)
        }
        fn unsubscribe_events(
            &mut self,
            tab_id: &str,
            sub_id: omasium_automation::EventSubscriptionId,
        ) {
            self.inner.unsubscribe_events(tab_id, sub_id);
        }
        fn poll_events(
            &mut self,
            tab_id: &str,
            sub_id: omasium_automation::EventSubscriptionId,
        ) -> Vec<PageEvent> {
            self.inner.poll_events(tab_id, sub_id)
        }
        fn add_route(
            &mut self,
            tab_id: &str,
            pattern: UrlPattern,
            handler: RouteHandler,
        ) -> Result<omasium_automation::RouteId, AutomationError> {
            self.inner.add_route(tab_id, pattern, handler)
        }
        fn remove_route(&mut self, tab_id: &str, route_id: omasium_automation::RouteId) -> bool {
            self.inner.remove_route(tab_id, route_id)
        }
        fn dispatch_network_request(
            &mut self,
            tab_id: &str,
            request: NetworkRequest,
        ) -> Result<Option<NetworkResponse>, AutomationError> {
            self.inner.dispatch_network_request(tab_id, request)
        }
        fn pop_pending_route(
            &mut self,
            tab_id: &str,
        ) -> Option<omasium_automation::PendingRouteRequest> {
            self.inner.pop_pending_route(tab_id)
        }
        fn complete_pending_route(
            &mut self,
            tab_id: &str,
            pending_id: u64,
            action: RouteAction,
        ) -> Result<NetworkResponse, AutomationError> {
            self.inner
                .complete_pending_route(tab_id, pending_id, action)
        }
    }

    let mut page = FakePage::new("t1", "https://app.local/anim", "Anim");
    page.add_element(
        FakeElement::new("jitter_btn", "button", "button")
            .with_name("Jitter")
            .with_box(BoundingBox::new(10.0, 10.0, 120.0, 36.0)),
    );
    let mut osc = OscillatingBackend {
        inner: FakePageBackend::with_page(page),
    };
    let loc = Locator::parse(r#"role=button[name="Jitter"]"#).unwrap();
    let err = ActionabilityEngine::click(&mut osc, "t1", &loc, &fast_action_opts(30), &cancel)
        .unwrap_err();
    assert!(matches!(
        err,
        AutomationError::Timeout {
            failing_check: Some(ActionabilityCheck::Stable),
            ..
        }
    ));
    assert!(osc.inner.recorded_actions().is_empty());

    // 2. Never repeat a submission on uncertain post-commit outcome!
    let mut sub_page = FakePage::new("t1", "https://app.local/pay", "Pay");
    sub_page.add_element(FakeElement::new("submit_once", "button", "button").with_name("Charge"));
    let mut backend = FakePageBackend::with_page(sub_page);
    let pay_loc = Locator::parse(r#"role=button[name="Charge"]"#).unwrap();
    let pat = UrlPattern::parse("**/api/never-arrives").unwrap();
    let err = expect_response(
        &mut backend,
        "t1",
        &pat,
        &fast_wait_opts(25),
        &cancel,
        |b| ActionabilityEngine::click(b, "t1", &pay_loc, &fast_action_opts(200), &cancel),
    )
    .unwrap_err();
    assert!(matches!(err, AutomationError::Timeout { .. }));
    // Submit click happened EXACTLY ONCE and was NEVER retried!
    assert_eq!(backend.recorded_actions().len(), 1);
}

#[test]
fn lua_full_playwright_locator_surface_oopif_and_look_only_boundary() {
    let mut page = FakePage::new("t1", "https://app.local/form", "Form");
    page.add_element(
        FakeElement::new("search_box", "input", "textbox")
            .with_placeholder("Search packages")
            .with_test_id("pkg-search"),
    );
    page.add_element(FakeElement::new("card_a", "div", "article").with_text("Alpha crate"));
    page.add_element(FakeElement::new("card_b", "div", "article").with_text("Beta crate"));
    page.add_frame(FakeFrame {
        frame_id: "oopif_child".to_owned(),
        parent_frame_id: Some("main".to_owned()),
        host_element_id: Some("iframe_host".to_owned()),
        url: "https://child.cross.test/widget".to_owned(),
        is_oopif: true,
        cdp_session_id: Some("sess_child".to_owned()),
    });
    page.add_element(
        FakeElement::new("iframe_host", "iframe", "iframe")
            .with_id_attr("child-frame")
            .with_child_frame("oopif_child"),
    );
    page.add_element(
        FakeElement::new("child_btn", "button", "button")
            .in_frame("oopif_child")
            .with_name("Confirm Inside OOPIF"),
    );
    page.add_element(
        FakeElement::new("delayed_banner", "div", "status")
            .with_text("Ready Now")
            .with_visible_at_frame(2),
    );

    let backend = Arc::new(Mutex::new(FakePageBackend::with_page(page)));
    let (_owner_broker, owner_caller) = make_owner_broker();
    let (_ext_broker, ext_caller) = make_external_broker();

    let script = r#"
        local page = omasium.tab("t1")
        local search = page:get_by_placeholder("Search packages")
        search:type("omas")
        search:type("ium")
        search:press("Enter")
        search:hover()

        local by_tid = page:get_by_test_id("pkg-search"):text_content()
        local card_count = page:get_by_role("article"):count()
        local beta_text = page:get_by_role("article"):filter({ has_text = "Beta" }):first():text_content()
        local second_card = page:get_by_role("article"):nth(1):text_content()
        local last_card = page:get_by_role("article"):last():text_content()

        page:get_by_text("Ready Now"):wait_for({ state = "visible", timeout = 500 })

        -- Cross-origin OOPIF interaction via frame_locator:
        page:frame_locator("iframe#child-frame"):get_by_role("button", { name = "Confirm Inside OOPIF" }):click()

        -- Race-free expect_navigation + omasium.open + Lua 5.4 real goto label + string literal safety:
        local nav = page:expect_navigation("**/done", function()
            page:goto("https://app.local/done")
        end)
        local second_page = omasium.open("https://app.local/extra")
        omasium.tab(second_page:tab_id()):goto("https://app.local/extra-2")
        local untouched_str = "keep page:goto('literal') verbatim"
        goto skip_unreachable
        untouched_str = "bad"
        ::skip_unreachable::

        return {
            by_tid = by_tid,
            card_count = card_count,
            beta_text = beta_text,
            second_card = second_card,
            last_card = last_card,
            nav_url = nav.url,
            opened_url = second_page:url(),
            untouched_str = untouched_str,
        }
    "#;

    let res = run_lua_workflow(
        script,
        LuaWorkflowConfig::default(),
        backend.clone(),
        None,
        SessionAuthority::owner(owner_caller),
        CancelToken::new(),
    )
    .expect("full Lua Playwright surface test should pass");

    assert_eq!(res.value["by_tid"], json!("omasium"));
    assert_eq!(res.value["card_count"], json!(2));
    assert_eq!(res.value["beta_text"], json!("Beta crate"));
    assert_eq!(res.value["second_card"], json!("Beta crate"));
    assert_eq!(res.value["last_card"], json!("Beta crate"));
    assert_eq!(res.value["nav_url"], json!("https://app.local/done"));
    assert_eq!(res.value["opened_url"], json!("https://app.local/extra-2"));
    assert_eq!(
        res.value["untouched_str"],
        json!("keep page:goto('literal') verbatim")
    );

    // Look-only external session can read URL/title/snapshot, but is strictly denied click/fill/open/eval!
    let look_auth = SessionAuthority::look_only(ext_caller);
    let ok_look = run_lua_workflow(
        r#"local p = omasium.tab("t1"); return { url = p:url(), title = p:title() }"#,
        LuaWorkflowConfig::default(),
        backend.clone(),
        None,
        look_auth.clone(),
        CancelToken::new(),
    )
    .expect("Look-only session should read metadata");
    assert_eq!(ok_look.value["url"], json!("https://app.local/done"));

    let deny_act = run_lua_workflow(
        r#"omasium.open("https://evil.test/")"#,
        LuaWorkflowConfig::default(),
        backend,
        None,
        look_auth,
        CancelToken::new(),
    )
    .unwrap_err();
    assert!(matches!(deny_act, AutomationError::PermissionDenied { .. }));
}

#[test]
fn dev_cdp_guard_supports_0600_unix_socket_stdio_pipe_and_ttl_expiry() {
    let mut guard = DevCdpGuard::new();
    let tmp = tempfile::tempdir().unwrap();
    let dev_profile = DevProfileKind::DisposableDev {
        profile_id: "prof_dev_02".to_owned(),
        name: "dev-ci".to_owned(),
        temp_root: tmp.path().to_path_buf(),
    };

    let unix_h = guard
        .open_session(
            dev_profile.clone(),
            CdpBindTransport::UnixSocket {
                path: tmp.path().join("cdp.sock"),
                file_mode: 0o600,
            },
            true,
            10_000,
            5_000,
        )
        .expect("0600 unix socket on disposable dev profile succeeds");
    assert!(unix_h.spec.endpoint_hint.contains("mode=0600"));

    let pipe_h = guard
        .open_session(
            dev_profile,
            CdpBindTransport::StdioPipe,
            true,
            10_000,
            5_000,
        )
        .expect("stdio pipe on disposable dev profile succeeds");
    assert_eq!(guard.active_count(), 2);

    // Expired session fails immediately and tears down.
    assert!(matches!(
        guard.authenticate(
            &unix_h.spec.session_id,
            unix_h.bearer_token.as_str(),
            15_001
        ),
        Err(DevCdpError::SessionRevoked { .. })
    ));
    assert_eq!(
        guard.session_state(&unix_h.spec.session_id),
        Some((DevCdpSessionState::Expired, true))
    );
    assert_eq!(guard.revoke_all(), 2);
    assert_eq!(pipe_h.cancel.reason(), Some(CancelReason::SessionRevoked));
    assert_eq!(guard.active_count(), 0);
}

#[test]
fn wait_for_url_timeout_redacts_query_fragment_and_userinfo() {
    use omasium_automation::{redact_url_origin, redact_url_origin_path, redact_url_pattern};

    assert_eq!(
        redact_url_origin(
            "https://alice:hunter2@auth.idp.example:8443/oauth2/authorize?code=SECRET_CODE&redirect_uri=https://console.example/cb&state=STATE123#id_token=JWT_SECRET"
        ),
        "https://auth.idp.example:8443"
    );
    assert_eq!(
        redact_url_origin_path(
            "https://alice:hunter2@auth.idp.example:8443/oauth2/authorize?code=SECRET_CODE&redirect_uri=https://console.example/cb&state=STATE123#id_token=JWT_SECRET"
        ),
        "https://auth.idp.example:8443/oauth2/authorize"
    );
    assert_eq!(
        redact_url_origin("data:text/html;base64,c2VjcmV0"),
        "data:[REDACTED]"
    );
    assert_eq!(
        redact_url_pattern("https://user:pass@console.example/cb?token=secret#frag"),
        "https://console.example/cb"
    );

    let mut backend = FakePageBackend::new();
    let page = FakePage::new(
        "t_oauth",
        "https://alice:hunter2@auth.idp.example/login?code=SUPER_SECRET_CODE&redirect_uri=https%3A%2F%2Fconsole.example%2Fcb&state=NONCE_999#access_token=TOK_XYZ",
        "Sign in",
    );
    backend.insert_page(page, true);

    let pat =
        UrlPattern::parse("https://console.example/dedicated/*?token=SHOULD_NOT_ECHO").unwrap();
    let cancel = CancelToken::new();
    let err = wait_for_url(&mut backend, "t_oauth", &pat, &fast_wait_opts(10), &cancel)
        .expect_err("expected timeout");
    let rendered = err.to_string();
    assert!(
        rendered.contains("https://auth.idp.example/login"),
        "expected redacted origin+path in timeout error: {rendered}"
    );
    for (idx, marker) in [
        "alice",
        "hunter2",
        "SUPER_SECRET_CODE",
        "redirect_uri",
        "NONCE_999",
        "TOK_XYZ",
        "SHOULD_NOT_ECHO",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            !rendered.contains(marker),
            "timeout error leaked disallowed test marker #{idx}"
        );
    }
}

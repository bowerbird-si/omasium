use omasium_protocol::{
    ActionCatalog, ActionDomain, ActionId, ActionRequest, ActionResponse, ActionStatus,
    AuthorityRequirement, EXIT_DENIED, EXIT_DISCONNECTED, EXIT_OK, EXIT_PENDING_DECISION,
    EXIT_STALE_TARGET, EXIT_TIMEOUT, EXIT_UNSUPPORTED, EventEnvelope, PROTOCOL_VERSION, TargetRef,
    coverage_report, describe_action, discovery::UncoveredReason, list_actions,
};
use serde_json::json;
use std::collections::BTreeSet;

#[test]
fn action_id_validation_and_exit_code_bijection() {
    assert_eq!(PROTOCOL_VERSION, 1);

    assert!(ActionId::try_new("tab.open").is_ok());
    assert!(ActionId::try_new("commands").is_ok());
    assert!(ActionId::try_new("auth.passkey_check").is_ok());
    assert!(ActionId::try_new("setup.vault").is_ok());

    assert!(ActionId::try_new("").is_err());
    assert!(ActionId::try_new("Tab.Open").is_err());
    assert!(ActionId::try_new("tab..open").is_err());
    assert!(ActionId::try_new(".tab.open").is_err());
    assert!(ActionId::try_new("tab.open ").is_err());

    let statuses = [
        (ActionStatus::Ok, EXIT_OK),
        (ActionStatus::PendingDecision, EXIT_PENDING_DECISION),
        (ActionStatus::Denied, EXIT_DENIED),
        (ActionStatus::Unsupported, EXIT_UNSUPPORTED),
        (ActionStatus::StaleTarget, EXIT_STALE_TARGET),
        (ActionStatus::Timeout, EXIT_TIMEOUT),
        (ActionStatus::Disconnected, EXIT_DISCONNECTED),
    ];
    let mut seen_codes = BTreeSet::new();
    for (status, expected_code) in statuses {
        assert_eq!(status.exit_code(), expected_code);
        assert_eq!(ActionStatus::from_exit_code(expected_code), Some(status));
        assert!(
            seen_codes.insert(expected_code),
            "duplicate exit code {expected_code}"
        );
    }
    assert_eq!(ActionStatus::from_exit_code(99), None);
}

#[test]
fn wire_types_and_event_jsonl_round_trip() {
    let req = ActionRequest::new("req_01", ActionId::new("tab.open"))
        .with_target(TargetRef::window("win_01"))
        .with_args(json!({ "url": "https://omasium.dev" }))
        .with_timeout_ms(5000);
    let encoded_req = serde_json::to_string(&req).unwrap();
    let decoded_req: ActionRequest = serde_json::from_str(&encoded_req).unwrap();
    assert_eq!(req, decoded_req);

    let pending = ActionResponse::pending_decision(&req, "dec_01", "human confirmation required");
    assert_eq!(pending.status, ActionStatus::PendingDecision);
    assert_eq!(pending.exit_code, EXIT_PENDING_DECISION);
    assert_eq!(pending.decision_id.as_deref(), Some("dec_01"));

    let evt = EventEnvelope {
        protocol_version: PROTOCOL_VERSION,
        event_id: "evt_01".into(),
        sequence: 1,
        timestamp_ms: 1_797_465_600_000,
        event_name: "tab.opened".into(),
        request_id: Some("req_01".into()),
        target: TargetRef::tab("tab_01"),
        payload: json!({ "url": "https://omasium.dev" }),
    };
    let line = evt.to_jsonl().unwrap();
    assert!(!line.contains('\n'));
    let parsed_evt: EventEnvelope = serde_json::from_str(&line).unwrap();
    assert_eq!(evt, parsed_evt);
}

#[test]
fn unified_catalog_registers_all_required_domains_and_actions() {
    let all = list_actions();
    assert!(
        all.len() >= 90,
        "expected comprehensive catalog, got {} actions",
        all.len()
    );

    let required_ids = [
        // Discovery
        "commands",
        "describe",
        "capabilities",
        // Core tab/window lifecycle
        "tab.open",
        "tab.activate",
        "tab.close",
        "tab.reload",
        "window.open",
        "window.list",
        // Split / detach
        "tab.detach",
        "tab.attach",
        "tab.split",
        "tab.swap_panes",
        "tab.flip_split",
        "tab.unsplit",
        "tab.focus_pane",
        // Organization
        "pin.add",
        "pin.remove",
        "pin.set_home",
        "pin.reset",
        "pin.move",
        "folder.create",
        "folder.rename",
        "folder.move",
        "folder.reorder",
        "folder.toggle",
        "folder.delete",
        "folder.reset_pins",
        "folder.hibernate",
        "folder.sync_items",
        "organization.stash",
        "organization.apply",
        "organization.undo",
        "overview.toggle",
        // Right Panel
        "panel.toggle",
        "panel.open",
        "panel.maximize",
        "panel.restore",
        // Reader / Bookmarks / Notes
        "reader.toggle",
        "bookmark.add",
        "bookmark.remove",
        "bookmark.list",
        "bookmark.import",
        "bookmark.export",
        "note.path",
        "note.read",
        "note.write",
        "note.append",
        "note.open",
        "note.search",
        "note.delete",
        // Shield
        "shield.status",
        "shield.set",
        "shield.allow",
        "shield.lists_list",
        "shield.lists_update",
        "shield.zap",
        // Routing / Peek
        "peek.open",
        "route.test",
        "route.list",
        "route.add",
        "route.remove",
        // Downloads / Media / PiP
        "downloads.list",
        "downloads.save",
        "downloads.copy_path",
        "downloads.cancel",
        "downloads.open",
        "media.list",
        "media.mute",
        "media.play_pause",
        "pip.toggle",
        "pip.close",
        // Memory
        "memory.status",
        "memory.workers",
        "memory.freeze",
        "memory.hibernate",
        "memory.wake",
        "memory.keep_awake",
        // Owner-only Auth / Extensions
        "ext.list",
        "ext.install",
        "ext.enable",
        "ext.disable",
        "ext.pin",
        "ext.unpin",
        "ext.update",
        "ext.remove",
        "setup.vault",
        "auth.passkey_check",
        "auth.passkey_ceremony",
        "auth.vault_autofill",
    ];

    for id in required_ids {
        assert!(
            describe_action(id).is_some(),
            "missing required catalog action '{id}'"
        );
    }

    // Strict owner-only / non-external invariants for Notes, Extensions, Vault, Auth.
    for spec in &all {
        if matches!(
            spec.domain,
            ActionDomain::Note | ActionDomain::Extension | ActionDomain::Auth
        ) {
            assert!(
                spec.forbids_external_clients,
                "action '{}' in {:?} must forbid external clients",
                spec.id, spec.domain
            );
            assert!(
                !spec.allows_organize_grant,
                "action '{}' in {:?} must not allow OrganizeGrant",
                spec.id, spec.domain
            );
            assert!(
                matches!(
                    spec.authority,
                    AuthorityRequirement::OwnerOnly | AuthorityRequirement::HumanDecisionOnly
                ),
                "action '{}' in {:?} has unexpected authority {:?}",
                spec.id,
                spec.domain,
                spec.authority
            );
        }
    }

    // Duplicate registration must be rejected.
    let mut custom = ActionCatalog::empty();
    let sample = describe_action("tab.open").unwrap();
    custom.register(sample.clone()).unwrap();
    assert!(custom.register(sample).is_err());
}

#[test]
fn coverage_report_verifies_owner_callable_and_human_decision_ui_actions() {
    let shipped_ok = [
        "tab.open",
        "tab.activate",
        "tab.close",
        "tab.split",
        "tab.detach",
        "organization.stash",
        "organization.undo",
        "panel.toggle",
        "reader.toggle",
        "shield.set",
        "peek.open",
        "pip.toggle",
        "auth.passkey_ceremony",
        "auth.vault_autofill",
        "sync.pair",
        "profile.transfer",
    ];
    let report = coverage_report(&shipped_ok);
    assert!(
        report.is_complete(),
        "expected complete coverage: {report:?}"
    );
    assert_eq!(report.total_shipped, shipped_ok.len());
    assert_eq!(report.owner_callable.len(), 12);
    assert_eq!(report.human_decision_only.len(), 4);

    // Unregistered shipped UI action must fail the release coverage check.
    let shipped_missing = ["tab.open", "ui.unwired_secret_action"];
    let failing = coverage_report(&shipped_missing);
    assert!(!failing.is_complete());
    assert_eq!(failing.uncovered.len(), 1);
    assert_eq!(failing.uncovered[0].action_id, "ui.unwired_secret_action");
    assert_eq!(
        failing.uncovered[0].reason,
        UncoveredReason::MissingFromCatalog
    );

    // An action registered with neither `owner_callable` nor `human_decision_only` must also fail.
    let mut broken_catalog = ActionCatalog::empty();
    let mut broken_spec = describe_action("tab.open").unwrap();
    broken_spec.owner_callable = false;
    broken_spec.human_decision_only = false;
    broken_catalog.register(broken_spec).unwrap();
    let broken_report =
        omasium_protocol::discovery::coverage_report_for_catalog(&broken_catalog, &["tab.open"]);
    assert!(!broken_report.is_complete());
    assert_eq!(
        broken_report.uncovered[0].reason,
        UncoveredReason::NeitherOwnerCallableNorHumanDecision
    );
}

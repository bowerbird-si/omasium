//! Headless Multi-Device Convergence, Transport, Crypto & Trust-Boundary
//! Verification Suite (`docs/sync.md` §6, `BWB-1623`–`1628`, `BWB-1630`–`1634`).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use omasium_config::{SyncConfig, SyncMode, SyncOpenTabsMode};
use omasium_core::{
    DesktopMapping, FolderKind, PinId, ProfileId, ProjectLink, UlidGenerator, WorkspaceId,
};
use omasium_store::snapshot::SavedScope;
use omasium_store::{
    HlcTimestamp, NoteScopeKind, ReadingStatus, SavedWorkspace, ShieldMode, Store,
};
use omasium_sync::{
    BowerbirdClient, BowerbirdRelay, CipherSuite, ConsumedNonceRegistry, DEFAULT_DBSC_WARNING,
    DataArtifactKind, DeviceId, DeviceIdentity, DeviceTabSnapshot, EncryptedEnvelope,
    EnvelopePayloadKind, FolderTransport, HeadlessRelay, KeyRing, MockTailscaleDiscovery,
    OpenTabEntry, OtherDevicesRegistry, PeerRegistry, ProfileTransferBundle, ProfileTransferItem,
    PullWorkspaceRequest, PullWorkspaceResponse, RawSyncCandidate, RelayInboxPayload, SyncBookmark,
    SyncCategory, SyncEngine, SyncError, SyncFolder, SyncHistoryVisit, SyncMasterKey, SyncNote,
    SyncOp, SyncPayload, SyncPin, SyncReadingItem, SyncRoutingRule, SyncShieldOverride, SyncState,
    SyncWorkspace, TailscalePeerDiscovery, TombstoneGcPolicy, TrustBoundaryFirewall, TrustTier,
    compute_sas, export_bundle, export_bundle_with_kdf, import_bundle,
    parse_tailscale_localapi_status, send_tab, sha256_hex, unwrap_master_key, wrap_master_key,
};
use std::collections::BTreeMap;
use tempfile::TempDir;

fn folder_sync_config(name: &str) -> SyncConfig {
    SyncConfig {
        mode: SyncMode::Folder,
        device_name: Some(name.to_owned()),
        ..Default::default()
    }
}

fn sample_bookmark(profile_id: ProfileId, url: &str, title: &str, tags: &str) -> SyncBookmark {
    SyncBookmark {
        profile_id,
        url: url.to_owned(),
        canonical_url: url.to_owned(),
        title: title.to_owned(),
        path_tags: tags.to_owned(),
        sort_key: "000010".to_owned(),
        created_at_ms: 1_700_000_000_000,
    }
}

fn sample_tab(id: &str, url: &str, title: &str, workspace: Option<&str>) -> OpenTabEntry {
    OpenTabEntry {
        tab_id: id.to_owned(),
        url: url.to_owned(),
        title: title.to_owned(),
        workspace_name: workspace.map(str::to_owned),
        is_pinned: false,
        is_active: false,
        is_private: false,
        has_active_loans_or_grants: false,
    }
}

fn pair_mutually(
    a_id: &DeviceIdentity,
    a_reg: &mut PeerRegistry,
    b_id: &DeviceIdentity,
    b_reg: &mut PeerRegistry,
    now_ms: u64,
) {
    let sas_ab = compute_sas(&a_id.public_key_bytes(), &b_id.public_key_bytes());
    let sas_ba = compute_sas(&b_id.public_key_bytes(), &a_id.public_key_bytes());
    assert_eq!(sas_ab, sas_ba, "SAS must be symmetric between peers");
    a_reg
        .pair_peer(a_id, b_id.descriptor(), &sas_ab, now_ms)
        .expect("pair b on a");
    b_reg
        .pair_peer(b_id, a_id.descriptor(), &sas_ba, now_ms)
        .expect("pair a on b");
}

// ---------------------------------------------------------------------------
// 1. 3-Device Offline Partition + Arbitrary Reordering + Duplicate Replay
// ---------------------------------------------------------------------------

#[test]
fn three_device_offline_partition_reordering_and_duplicate_replay_converges_identically() {
    let mut ulids = UlidGenerator::with_seed(0x5EED_1623);
    let profile_id = ProfileId::from_ulid(ulids.generate(1_000));
    let ws_shell_id = WorkspaceId::from_ulid(ulids.generate(1_001));
    let bm_shared_id = ulids.generate(1_002).to_string();
    let bm_mbp_id = ulids.generate(1_003).to_string();
    let pin_shared_id = PinId::from_ulid(ulids.generate(1_004))
        .as_ulid()
        .to_string();
    let folder_id = ulids.generate(1_005).to_string();
    let rl_id = ulids.generate(1_006).to_string();
    let note_id = ulids.generate(1_007).to_string();
    let shield_id = ulids.generate(1_008).to_string();
    let route_id = ulids.generate(1_009).to_string();

    let mut mbp =
        SyncEngine::new(DeviceId::new("dev_mbp").unwrap(), folder_sync_config("mbp")).unwrap();
    let mut rz =
        SyncEngine::new(DeviceId::new("dev_rz").unwrap(), folder_sync_config("rz")).unwrap();
    let mut asahi = SyncEngine::new(
        DeviceId::new("dev_asahi").unwrap(),
        folder_sync_config("asahi"),
    )
    .unwrap();

    // Common baseline before offline partition.
    let base_body = "# Article\nInitial extracted text.\n";
    let base_sha = sha256_hex(base_body.as_bytes());

    let init_ops = vec![
        mbp.upsert_bookmark(
            &bm_shared_id,
            sample_bookmark(profile_id, "https://rust-lang.org/", "Rust", "lang"),
            10_000,
        )
        .unwrap(),
        mbp.upsert_pin(
            &pin_shared_id,
            SyncPin {
                is_global: false,
                scope: Some(SavedScope::Workspace(ws_shell_id)),
                folder_id: None,
                profile_id,
                title: "GitHub".to_owned(),
                home_url: "https://github.com/".to_owned(),
                current_url: "https://github.com/notifications".to_owned(),
                sort_key: "000001".to_owned(),
            },
            10_010,
        )
        .unwrap(),
        mbp.upsert_reading_item(
            &rl_id,
            SyncReadingItem {
                url: "https://example.org/post".to_owned(),
                canonical_url: "https://example.org/post".to_owned(),
                title: "Local-First CRDTs".to_owned(),
                site: "example.org".to_owned(),
                author: Some("Ada".to_owned()),
                relative_path: "2026-12-16-crdts.md".to_owned(),
                content_sha256: base_sha.clone(),
                base_content_sha256: None,
                body_markdown: Some(base_body.to_owned()),
                status: ReadingStatus::Unread,
                scroll_pct_bps: 0,
                word_count: 500,
                tags: vec!["sync".to_owned()],
                saved_at_ms: 10_020,
            },
            10_020,
        )
        .unwrap(),
    ];

    rz.apply_remote_ops(&init_ops, 10_050).unwrap();
    asahi.apply_remote_ops(&init_ops, 10_060).unwrap();

    // --- 3-WAY OFFLINE PARTITION ---
    // Device A (mbp) edits bookmark title, pin home_url, creates new bookmark,
    // edits reading-list body offline, updates shield override, publishes open tabs.
    let mut mbp_patch = BTreeMap::new();
    mbp_patch.insert(
        "title".to_owned(),
        serde_json::Value::String("Rust Programming Language".to_owned()),
    );
    let mbp_op1 = mbp
        .patch_entity(SyncCategory::Bookmarks, &bm_shared_id, mbp_patch, 20_000)
        .unwrap();

    let mut mbp_pin_patch = BTreeMap::new();
    mbp_pin_patch.insert(
        "home_url".to_owned(),
        serde_json::Value::String("https://github.com/bowerbird-si".to_owned()),
    );
    let mbp_op2 = mbp
        .patch_entity(
            SyncCategory::PinsAndFolders,
            &pin_shared_id,
            mbp_pin_patch,
            20_010,
        )
        .unwrap();
    let mbp_op3 = mbp
        .upsert_bookmark(
            &bm_mbp_id,
            sample_bookmark(profile_id, "https://omarchy.org/", "Omarchy", "linux"),
            20_020,
        )
        .unwrap();
    let mbp_body = "# Article\nInitial extracted text.\n\nNote from mbp while offline.\n";
    let mbp_op4 = mbp
        .upsert_reading_item(
            &rl_id,
            SyncReadingItem {
                url: "https://example.org/post".to_owned(),
                canonical_url: "https://example.org/post".to_owned(),
                title: "Local-First CRDTs".to_owned(),
                site: "example.org".to_owned(),
                author: Some("Ada".to_owned()),
                relative_path: "2026-12-16-crdts.md".to_owned(),
                content_sha256: sha256_hex(mbp_body.as_bytes()),
                base_content_sha256: Some(base_sha.clone()),
                body_markdown: Some(mbp_body.to_owned()),
                status: ReadingStatus::Reading,
                scroll_pct_bps: 2500,
                word_count: 520,
                tags: vec!["sync".to_owned(), "crdt".to_owned()],
                saved_at_ms: 10_020,
            },
            20_030,
        )
        .unwrap();
    let mbp_op5 = mbp
        .upsert_shield_override(
            &shield_id,
            SyncShieldOverride {
                host: "docs.rs".to_owned(),
                mode: ShieldMode::Strict,
                allowed_hosts: vec!["static.docs.rs".to_owned()],
            },
            20_040,
        )
        .unwrap();
    let mbp_op6 = mbp
        .publish_open_tabs(
            vec![sample_tab(
                "t1",
                "https://rust-lang.org/",
                "Rust",
                Some("shell"),
            )],
            20_050,
        )
        .unwrap();

    // Device B (rz) concurrently patches the SAME bookmark's path_tags & sort_key,
    // updates the SAME pin's current_url, makes a concurrent offline edit to the
    // SAME reading-list body (higher wall time -> becomes primary, mbp becomes conflict copy!),
    // adds a note & routing rule, and publishes its own open tabs.
    let mut rz_patch = BTreeMap::new();
    rz_patch.insert(
        "path_tags".to_owned(),
        serde_json::Value::String("lang/rust/systems".to_owned()),
    );
    rz_patch.insert(
        "sort_key".to_owned(),
        serde_json::Value::String("000002".to_owned()),
    );
    let rz_op1 = rz
        .patch_entity(SyncCategory::Bookmarks, &bm_shared_id, rz_patch, 20_060)
        .unwrap();

    let mut rz_pin_patch = BTreeMap::new();
    rz_pin_patch.insert(
        "current_url".to_owned(),
        serde_json::Value::String("https://github.com/bowerbird-si/omarchy-browser".to_owned()),
    );
    let rz_op2 = rz
        .patch_entity(
            SyncCategory::PinsAndFolders,
            &pin_shared_id,
            rz_pin_patch,
            20_070,
        )
        .unwrap();
    let rz_body = "# Article\nInitial extracted text.\n\nAnnotation from rz devbox.\n";
    let rz_op3 = rz
        .upsert_reading_item(
            &rl_id,
            SyncReadingItem {
                url: "https://example.org/post".to_owned(),
                canonical_url: "https://example.org/post".to_owned(),
                title: "Local-First CRDTs".to_owned(),
                site: "example.org".to_owned(),
                author: Some("Ada".to_owned()),
                relative_path: "2026-12-16-crdts.md".to_owned(),
                content_sha256: sha256_hex(rz_body.as_bytes()),
                base_content_sha256: Some(base_sha),
                body_markdown: Some(rz_body.to_owned()),
                status: ReadingStatus::Reading,
                scroll_pct_bps: 6000,
                word_count: 525,
                tags: vec!["sync".to_owned(), "devbox".to_owned()],
                saved_at_ms: 10_020,
            },
            20_080,
        )
        .unwrap();
    let note_body = "## Shell workspace notes\n- Test HLC convergence.\n";
    let rz_op4 = rz
        .upsert_note(
            &note_id,
            SyncNote {
                scope_kind: NoteScopeKind::Workspace,
                canonical_url: None,
                pin_id: None,
                workspace_id: Some(ws_shell_id),
                relative_path: "shell-notes.md".to_owned(),
                title: "Shell Notes".to_owned(),
                content_sha256: sha256_hex(note_body.as_bytes()),
                base_content_sha256: None,
                body_markdown: note_body.to_owned(),
                updated_at_ms: 20_090,
            },
            20_090,
        )
        .unwrap();
    let rz_op5 = rz
        .upsert_routing_rule(
            &route_id,
            SyncRoutingRule {
                pattern: "*.linear.app".to_owned(),
                target_workspace: Some("shell".to_owned()),
                target_profile: Some("Main".to_owned()),
                priority: 10,
                enabled: true,
            },
            20_100,
        )
        .unwrap();
    let rz_op6 = rz
        .publish_open_tabs(
            vec![sample_tab(
                "t9",
                "https://linear.app/",
                "Linear",
                Some("shell"),
            )],
            20_110,
        )
        .unwrap();

    // Device C (asahi) concurrently defines workspace, folder, patches reading status,
    // and publishes its open tabs.
    let asahi_op1 = asahi
        .upsert_workspace(
            ws_shell_id.as_ulid().to_string(),
            SyncWorkspace {
                name: "shell".to_owned(),
                icon: Some("terminal".to_owned()),
                assigned_profile_id: Some(profile_id),
                project_link: Some(ProjectLink {
                    git_repo: Some("~/Projects/shell".to_owned()),
                    t3_project: Some("omarchy-browser".to_owned()),
                    dev_machine: Some("rz".to_owned()),
                }),
                cleanup_override: None,
                sort_key: "000001".to_owned(),
            },
            20_015,
        )
        .unwrap();
    let asahi_op2 = asahi
        .upsert_folder(
            &folder_id,
            SyncFolder {
                scope: SavedScope::Workspace(ws_shell_id),
                parent_folder_id: None,
                title: "Docs".to_owned(),
                kind: FolderKind::Pinned,
                collapsed: false,
                sort_key: "000005".to_owned(),
            },
            20_025,
        )
        .unwrap();
    let mut asahi_rl_patch = BTreeMap::new();
    asahi_rl_patch.insert(
        "status".to_owned(),
        serde_json::Value::String("archived".to_owned()),
    );
    let asahi_op3 = asahi
        .patch_entity(SyncCategory::ReadingList, &rl_id, asahi_rl_patch, 20_200)
        .unwrap();
    let asahi_op4 = asahi
        .publish_open_tabs(
            vec![sample_tab(
                "t42",
                "https://docs.rs/",
                "Docs.rs",
                Some("research"),
            )],
            20_210,
        )
        .unwrap();

    let mbp_ops = vec![mbp_op1, mbp_op2, mbp_op3, mbp_op4, mbp_op5, mbp_op6];
    let rz_ops = vec![rz_op1, rz_op2, rz_op3, rz_op4, rz_op5, rz_op6];
    let asahi_ops = vec![asahi_op1, asahi_op2, asahi_op3, asahi_op4];

    // --- ARBITRARY REORDERING + DUPLICATE REPLAY ---
    // Deliver to mbp: reversed rz, forward asahi, duplicate rz, duplicate init.
    let mut to_mbp: Vec<SyncOp> = rz_ops.iter().rev().cloned().collect();
    to_mbp.extend(asahi_ops.iter().cloned());
    to_mbp.extend(rz_ops.iter().take(3).cloned());
    to_mbp.extend(init_ops.iter().cloned());
    mbp.apply_remote_ops(&to_mbp, 30_000).unwrap();

    // Deliver to rz: reversed asahi, shuffled mbp, duplicate mbp & asahi.
    let mut to_rz: Vec<SyncOp> = asahi_ops.iter().rev().cloned().collect();
    to_rz.push(mbp_ops[4].clone());
    to_rz.push(mbp_ops[0].clone());
    to_rz.push(mbp_ops[5].clone());
    to_rz.push(mbp_ops[2].clone());
    to_rz.push(mbp_ops[1].clone());
    to_rz.push(mbp_ops[3].clone());
    to_rz.extend(mbp_ops.iter().rev().cloned());
    to_rz.extend(asahi_ops.iter().cloned());
    rz.apply_remote_ops(&to_rz, 30_000).unwrap();

    // Deliver to asahi: interleaved mbp/rz + duplicates.
    let mut to_asahi = Vec::new();
    for i in 0..mbp_ops.len().max(rz_ops.len()) {
        if let Some(op) = rz_ops.get(i) {
            to_asahi.push(op.clone());
        }
        if let Some(op) = mbp_ops.get(i) {
            to_asahi.push(op.clone());
        }
    }
    to_asahi.extend(rz_ops.iter().cloned());
    to_asahi.extend(mbp_ops.iter().cloned());
    asahi.apply_remote_ops(&to_asahi, 30_000).unwrap();

    // EXACT BIT-FOR-BIT CONVERGENCE: A == B == C!
    assert_eq!(
        mbp.state(),
        rz.state(),
        "mbp and rz states must converge identically"
    );
    assert_eq!(
        rz.state(),
        asahi.state(),
        "rz and asahi states must converge identically"
    );
    let digest_a = mbp.state().state_digest().unwrap();
    let digest_b = rz.state().state_digest().unwrap();
    let digest_c = asahi.state().state_digest().unwrap();
    assert_eq!(digest_a, digest_b);
    assert_eq!(digest_b, digest_c);

    // Verify per-field LWW merged BOTH mbp's title AND rz's path_tags/sort_key!
    let bookmarks = mbp.state().live_bookmarks().unwrap();
    let shared_bm = bookmarks
        .iter()
        .find(|b| b.id.to_string() == bm_shared_id)
        .expect("shared bookmark present");
    assert_eq!(shared_bm.title, "Rust Programming Language");
    assert_eq!(shared_bm.path_tags, "lang/rust/systems");
    assert_eq!(shared_bm.sort_key, "000002");

    // Verify per-field LWW preserved BOTH mbp's home_url AND rz's current_url on pin!
    let pins = mbp.state().live_pins().unwrap();
    let (_, shared_pin) = pins
        .iter()
        .find(|(id, _)| id == &pin_shared_id)
        .expect("shared pin present");
    assert_eq!(shared_pin.home_url, "https://github.com/bowerbird-si");
    assert_eq!(
        shared_pin.current_url,
        "https://github.com/bowerbird-si/omarchy-browser"
    );

    // Verify concurrent Reading List body edit generated identical deterministic conflict copy!
    let rl_items = mbp.state().live_reading_items().unwrap();
    assert_eq!(rl_items.len(), 1);
    let rl_item = &rl_items[0];
    assert_eq!(rl_item.record.status, ReadingStatus::Archived); // asahi's patch at 20_200 won!
    assert_eq!(rl_item.body_markdown.as_deref(), Some(rz_body));
    assert_eq!(
        rl_item.conflict_copies.len(),
        1,
        "mbp's concurrent edit must survive as a conflict copy"
    );
    assert_eq!(
        rl_item.conflict_copies[0].authored_by,
        DeviceId::new("dev_mbp").unwrap()
    );
    assert_eq!(rl_item.conflict_copies[0].body_markdown, mbp_body);
    assert!(
        rl_item.conflict_copies[0]
            .conflict_filename
            .contains("conflict-dev_mbp")
    );

    // Verify open tabs stayed atomic per-device (never merged into a single strip).
    let other_on_mbp = mbp.state().other_devices_tabs(mbp.device_id());
    assert_eq!(other_on_mbp.len(), 2);
    assert!(other_on_mbp.contains_key(&DeviceId::new("dev_rz").unwrap()));
    assert!(other_on_mbp.contains_key(&DeviceId::new("dev_asahi").unwrap()));

    // Verify pure join-semilattice commutativity, associativity, idempotence on SyncState.
    let mut s1 = SyncState::default();
    for op in &mbp_ops {
        s1.apply_op(op, None).unwrap();
    }
    let mut s2 = SyncState::default();
    for op in &rz_ops {
        s2.apply_op(op, None).unwrap();
    }
    let mut s3 = SyncState::default();
    for op in &asahi_ops {
        s3.apply_op(op, None).unwrap();
    }

    let mut ab = s1.clone();
    ab.merge_state(&s2);
    let mut ba = s2.clone();
    ba.merge_state(&s1);
    assert_eq!(ab, ba, "state merge must be commutative");

    let mut ab_c = ab.clone();
    ab_c.merge_state(&s3);
    let mut bc = s2.clone();
    bc.merge_state(&s3);
    let mut a_bc = s1.clone();
    a_bc.merge_state(&bc);
    assert_eq!(ab_c, a_bc, "state merge must be associative");

    let mut idem = ab_c.clone();
    idem.merge_state(&ab_c);
    assert_eq!(idem, ab_c, "state merge must be idempotent");
}

// ---------------------------------------------------------------------------
// 2. Tombstone Non-Resurrection After Offline Partition & Retention GC
// ---------------------------------------------------------------------------

#[test]
fn tombstone_never_resurrects_after_offline_partition_and_gc() {
    let mut ulids = UlidGenerator::with_seed(0x5EED_1623);
    let profile_id = ProfileId::from_ulid(ulids.generate(1_000));
    let bm_id = ulids.generate(1_001).to_string();
    let pin_id = ulids.generate(1_002).to_string();

    let mut mbp =
        SyncEngine::new(DeviceId::new("dev_mbp").unwrap(), folder_sync_config("mbp")).unwrap();
    let mut rz =
        SyncEngine::new(DeviceId::new("dev_rz").unwrap(), folder_sync_config("rz")).unwrap();
    let mut asahi = SyncEngine::new(
        DeviceId::new("dev_asahi").unwrap(),
        folder_sync_config("asahi"),
    )
    .unwrap();

    // Create bookmark + pin on mbp and replicate to rz & asahi.
    let create_bm = mbp
        .upsert_bookmark(
            &bm_id,
            sample_bookmark(profile_id, "https://old.example/", "Old Bookmark", "temp"),
            10_000,
        )
        .unwrap();
    let create_pin = mbp
        .upsert_pin(
            &pin_id,
            SyncPin {
                is_global: true,
                scope: None,
                folder_id: None,
                profile_id,
                title: "Temp Pin".to_owned(),
                home_url: "https://temp.example/".to_owned(),
                current_url: "https://temp.example/".to_owned(),
                sort_key: "000001".to_owned(),
            },
            10_010,
        )
        .unwrap();
    rz.apply_remote_ops(&[create_bm.clone(), create_pin.clone()], 10_020)
        .unwrap();
    asahi
        .apply_remote_ops(&[create_bm.clone(), create_pin.clone()], 10_020)
        .unwrap();

    // Partition: mbp deletes both at t=20_000.
    let del_bm = mbp
        .delete_entity(
            SyncCategory::Bookmarks,
            &bm_id,
            Some("user_deleted".to_owned()),
            20_000,
        )
        .unwrap();
    let del_pin = mbp
        .delete_entity(SyncCategory::PinsAndFolders, &pin_id, None, 20_010)
        .unwrap();

    // Meanwhile offline rz edits the bookmark & pin even with a skewed HIGHER clock (t=25_000)!
    let mut stale_patch = BTreeMap::new();
    stale_patch.insert(
        "title".to_owned(),
        serde_json::Value::String("Offline Skewed Edit".to_owned()),
    );
    let rz_edit_bm = rz
        .patch_entity(SyncCategory::Bookmarks, &bm_id, stale_patch, 25_000)
        .unwrap();
    let rz_edit_pin = rz
        .upsert_pin(
            &pin_id,
            SyncPin {
                is_global: true,
                scope: None,
                folder_id: None,
                profile_id,
                title: "Offline Skewed Pin".to_owned(),
                home_url: "https://temp.example/v2".to_owned(),
                current_url: "https://temp.example/v2".to_owned(),
                sort_key: "000001".to_owned(),
            },
            25_010,
        )
        .unwrap();

    // Reconnect in different orders AND replay stale create ops!
    mbp.apply_remote_ops(
        &[rz_edit_bm.clone(), rz_edit_pin.clone(), create_bm.clone()],
        30_000,
    )
    .unwrap();
    rz.apply_remote_ops(
        &[del_bm.clone(), del_pin.clone(), create_pin.clone()],
        30_000,
    )
    .unwrap();
    asahi
        .apply_remote_ops(
            &[
                del_bm.clone(),
                rz_edit_bm.clone(),
                rz_edit_pin.clone(),
                del_pin.clone(),
                create_bm.clone(),
            ],
            30_000,
        )
        .unwrap();

    // Delete-wins guarantees ZERO resurrection on all 3 devices!
    assert!(mbp.state().live_bookmarks().unwrap().is_empty());
    assert!(rz.state().live_bookmarks().unwrap().is_empty());
    assert!(asahi.state().live_bookmarks().unwrap().is_empty());
    assert!(mbp.state().live_pins().unwrap().is_empty());
    assert!(rz.state().live_pins().unwrap().is_empty());
    assert!(asahi.state().live_pins().unwrap().is_empty());
    assert_eq!(mbp.state(), rz.state());
    assert_eq!(rz.state(), asahi.state());
    assert_eq!(mbp.state().tombstone_count(), 2);

    // Configurable retention GC: must retain before retention window and before all peers ack!
    let policy = TombstoneGcPolicy {
        retention_ms: 100_000,
        require_all_peers_acked: true,
    };
    mbp.record_peer_cursor(
        DeviceId::new("dev_rz").unwrap(),
        rz.state().device_watermarks.clone(),
    );
    // Register asahi with stale cursor (has not acked seq 4 yet).
    let mut stale_asahi_cursor = BTreeMap::new();
    stale_asahi_cursor.insert(DeviceId::new("dev_mbp").unwrap(), 2);
    mbp.record_peer_cursor(DeviceId::new("dev_asahi").unwrap(), stale_asahi_cursor);

    // Too early (age = 50_000 < 100_000) -> retain.
    let gc_early = mbp.compact_tombstones(70_000, &policy);
    assert_eq!(gc_early.compacted, 0);
    assert_eq!(gc_early.retained, 2);

    // Old enough (age = 150_000 >= 100_000), but asahi hasn't acked -> still retain!
    let gc_unacked = mbp.compact_tombstones(170_000, &policy);
    assert_eq!(gc_unacked.compacted, 0);
    assert_eq!(gc_unacked.retained, 2);

    // Once asahi acks full watermarks -> both tombstones compact cleanly!
    mbp.record_peer_cursor(
        DeviceId::new("dev_asahi").unwrap(),
        asahi.state().device_watermarks.clone(),
    );
    let gc_done = mbp.compact_tombstones(170_000, &policy);
    assert_eq!(gc_done.compacted, 2);
    assert_eq!(gc_done.retained, 0);
    assert_eq!(mbp.state().tombstone_count(), 0);

    // Even AFTER tombstone GC, a brand-new late offline op against the compacted ULID
    // MUST STILL NOT resurrect the deleted bookmark!
    let late_zombie_op = SyncOp::new_checked(
        DeviceId::new("dev_ghost").unwrap(),
        1,
        HlcTimestamp::new(999_999, 0, "dev_ghost").unwrap(),
        SyncCategory::Bookmarks,
        &bm_id,
        SyncPayload::UpsertBookmark(sample_bookmark(
            profile_id,
            "https://old.example/",
            "Zombie Bookmark",
            "zombie",
        )),
    )
    .unwrap();
    mbp.apply_remote_op(&late_zombie_op, 180_000).unwrap();
    assert!(
        mbp.state().live_bookmarks().unwrap().is_empty(),
        "compacted tombstoned entity must never resurrect from late remote op"
    );
}

// ---------------------------------------------------------------------------
// 3. Per-Category Opt-In Filter Honoring SyncConfig Toggles
// ---------------------------------------------------------------------------

#[test]
fn category_filter_honors_sync_config_toggles() {
    let mut ulids = UlidGenerator::with_seed(0x5EED_1623);
    let profile_id = ProfileId::from_ulid(ulids.generate(1_000));

    // Default SyncConfig has mode = Off and include.history = false.
    let default_cfg = SyncConfig::default();
    assert_eq!(default_cfg.mode, SyncMode::Off);
    assert!(!default_cfg.include.history);

    let mut off_engine =
        SyncEngine::new(DeviceId::new("dev_off").unwrap(), default_cfg.clone()).unwrap();
    assert!(!off_engine.filter().is_sync_active());
    // Folder sync when mode = Off does zero disk I/O.
    let dir = TempDir::new().unwrap();
    let transport = FolderTransport::open(dir.path(), DeviceId::new("dev_off").unwrap()).unwrap();
    let report = off_engine.sync_folder(&transport, 1_000).unwrap();
    assert_eq!(report.ops_appended, 0);
    assert_eq!(report.shards_scanned, 0);

    // Active Folder sync with default include toggles: History is OFF by default.
    let mut cfg = folder_sync_config("mbp");
    let mut engine = SyncEngine::new(DeviceId::new("dev_mbp").unwrap(), cfg.clone()).unwrap();
    let hist_visit = SyncHistoryVisit {
        profile_id,
        workspace_id: None,
        url: "https://example.com/article".to_owned(),
        host: "example.com".to_owned(),
        title: "Article".to_owned(),
        excerpt: "Summary".to_owned(),
        visited_at_ms: 10_000,
        is_private: false,
    };
    let err = engine
        .upsert_history(
            ulids.generate(1_001).to_string(),
            hist_visit.clone(),
            10_000,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        SyncError::CategoryDisabled(SyncCategory::History)
    ));

    // Now opt in to History, disable Bookmarks and OpenTabs.
    cfg.include.history = true;
    cfg.include.bookmarks = false;
    cfg.include.open_tabs = SyncOpenTabsMode::Off;
    let mut custom = SyncEngine::new(DeviceId::new("dev_custom").unwrap(), cfg).unwrap();

    let hist_op = custom
        .upsert_history(ulids.generate(1_002).to_string(), hist_visit, 10_100)
        .unwrap();
    assert_eq!(custom.state().live_history().unwrap().len(), 1);
    assert!(matches!(
        custom.upsert_bookmark(
            ulids.generate(1_003).to_string(),
            sample_bookmark(profile_id, "https://example.com/", "Disabled", ""),
            10_200,
        ),
        Err(SyncError::CategoryDisabled(SyncCategory::Bookmarks))
    ));
    assert!(matches!(
        custom.publish_open_tabs(vec![], 10_300),
        Err(SyncError::CategoryDisabled(SyncCategory::OpenTabs))
    ));

    // Remote history op applied to default engine (history = false) is cleanly filtered out.
    let summary = engine.apply_remote_ops(&[hist_op], 10_400).unwrap();
    assert_eq!(summary.filtered_out, 1);
    assert!(engine.state().live_history().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// 4. Hard Tier-C & Tier-B Trust Boundary Firewall Tests
// ---------------------------------------------------------------------------

#[test]
fn trust_boundary_firewall_strictly_rejects_tier_c_and_tier_b_from_oplogs() {
    let tier_c_kinds = [
        DataArtifactKind::PrivateWindow,
        DataArtifactKind::PrivateTab,
        DataArtifactKind::PrivateDownload,
        DataArtifactKind::BrokerSessionToken,
        DataArtifactKind::AgentGrantOrLoan,
        DataArtifactKind::PairingSecret,
        DataArtifactKind::VaultCredential,
        DataArtifactKind::LocalDevicePathOrSocket,
        DataArtifactKind::HyprlandDesktopMapping,
        DataArtifactKind::WebAuthnPasskeySession,
        DataArtifactKind::HttpOrGpuCache,
        DataArtifactKind::LocalConfigLua,
    ];
    for kind in tier_c_kinds {
        assert_eq!(TrustBoundaryFirewall::classify(kind), TrustTier::TierC);
        assert!(matches!(
            TrustBoundaryFirewall::assert_oplog_allowed(kind),
            Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                ..
            })
        ));
        // Tier C is refused even for user-confirmed profile transfers!
        assert!(matches!(
            TrustBoundaryFirewall::assert_profile_transfer_allowed(kind, true),
            Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                ..
            })
        ));
    }

    let tier_b_kinds = [
        DataArtifactKind::Cookies,
        DataArtifactKind::SiteStorage,
        DataArtifactKind::PasswordDb,
        DataArtifactKind::ActiveSiteSignIn,
    ];
    for kind in tier_b_kinds {
        assert_eq!(TrustBoundaryFirewall::classify(kind), TrustTier::TierB);
        assert!(matches!(
            TrustBoundaryFirewall::assert_oplog_allowed(kind),
            Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierB,
                ..
            })
        ));
        // Tier B requires explicit user confirmation even for one-time profile transfers!
        assert!(matches!(
            TrustBoundaryFirewall::assert_profile_transfer_allowed(kind, false),
            Err(SyncError::TransferNotConfirmed)
        ));
        assert!(TrustBoundaryFirewall::assert_profile_transfer_allowed(kind, true).is_ok());
    }

    // Untyped candidate firewall checks.
    let mut priv_cand = RawSyncCandidate::ordinary(DataArtifactKind::OpenTabSnapshot);
    priv_cand.is_private = true;
    assert!(matches!(
        TrustBoundaryFirewall::check_candidate_for_oplog(&priv_cand),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierC,
            ..
        })
    ));

    let mut loan_cand = RawSyncCandidate::ordinary(DataArtifactKind::OpenTabSnapshot);
    loan_cand.has_active_loans_or_grants = true;
    assert!(matches!(
        TrustBoundaryFirewall::check_candidate_for_oplog(&loan_cand),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierC,
            ..
        })
    ));

    let mut cookie_cand = RawSyncCandidate::ordinary(DataArtifactKind::Bookmark);
    cookie_cand.contains_cookies_or_tokens = true;
    assert!(matches!(
        TrustBoundaryFirewall::check_candidate_for_oplog(&cookie_cand),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierB,
            ..
        })
    ));

    // Runtime deep-inspection tests on SyncEngine writes!
    let mut ulids = UlidGenerator::with_seed(0x5EED_1623);
    let profile_id = ProfileId::from_ulid(ulids.generate(1_000));
    let mut cfg = folder_sync_config("mbp");
    cfg.include.history = true;
    let mut engine = SyncEngine::new(DeviceId::new("dev_mbp").unwrap(), cfg).unwrap();

    // Private open tab rejected!
    let mut priv_tab = sample_tab("t_priv", "https://private.example/", "Private", None);
    priv_tab.is_private = true;
    assert!(matches!(
        engine.publish_open_tabs(vec![priv_tab], 1_000),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierC,
            ..
        })
    ));

    // Active broker loan/grant tab rejected!
    let mut loaned_tab = sample_tab("t_loan", "https://work.example/", "Work", None);
    loaned_tab.has_active_loans_or_grants = true;
    assert!(matches!(
        engine.publish_open_tabs(vec![loaned_tab], 1_010),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierC,
            ..
        })
    ));

    // Private history visit rejected!
    assert!(matches!(
        engine.upsert_history(
            ulids.generate(1_002).to_string(),
            SyncHistoryVisit {
                profile_id,
                workspace_id: None,
                url: "https://secret.example/".to_owned(),
                host: "secret.example".to_owned(),
                title: "Secret".to_owned(),
                excerpt: String::new(),
                visited_at_ms: 1_020,
                is_private: true,
            },
            1_020,
        ),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierC,
            ..
        })
    ));

    // Smuggled Tier-B & Tier-C patch fields rejected!
    for (forbidden_key, expected_tier) in [
        ("cookies", TrustTier::TierB),
        ("password_db", TrustTier::TierB),
        ("site_storage", TrustTier::TierB),
        ("broker_session_token", TrustTier::TierC),
        ("vault_credential", TrustTier::TierC),
        ("webauthn_session", TrustTier::TierC),
        ("desktop_mapping", TrustTier::TierC),
        ("pairing_secret", TrustTier::TierC),
    ] {
        let mut fields = BTreeMap::new();
        fields.insert(
            forbidden_key.to_owned(),
            serde_json::Value::String("leaked".to_owned()),
        );
        let err = engine
            .patch_entity(SyncCategory::Bookmarks, "ent_1", fields, 1_030)
            .unwrap_err();
        assert!(
            matches!(err, SyncError::BoundaryViolation { tier, .. } if tier == expected_tier),
            "expected {expected_tier:?} violation for key '{forbidden_key}', got {err:?}"
        );
    }

    // Forbidden local URL schemes, credentials in URL, and broker token values rejected!
    for bad_url in [
        "file:///etc/passwd",
        "unix:///run/user/1000/omasium-broker.sock",
        "omasium-vault://default/github",
        "javascript:alert(1)",
        "https://alice:hunter2@example.com/login",
    ] {
        assert!(
            matches!(
                engine.upsert_bookmark(
                    ulids.generate(1_004).to_string(),
                    sample_bookmark(profile_id, bad_url, "Bad", ""),
                    1_040,
                ),
                Err(SyncError::BoundaryViolation {
                    tier: TrustTier::TierC,
                    ..
                })
            ),
            "expected TierC rejection for URL '{bad_url}'"
        );
    }

    // Smuggled broker token inside bookmark title rejected!
    assert!(matches!(
        engine.upsert_bookmark(
            ulids.generate(1_005).to_string(),
            sample_bookmark(
                profile_id,
                "https://example.com/",
                "omasium_broker_tok_deadbeef",
                "",
            ),
            1_050,
        ),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierC,
            ..
        })
    ));

    // Path traversal / local socket path in note relative_path rejected!
    assert!(matches!(
        engine.upsert_note(
            ulids.generate(1_006).to_string(),
            SyncNote {
                scope_kind: NoteScopeKind::Page,
                canonical_url: Some("https://example.com/".to_owned()),
                pin_id: None,
                workspace_id: None,
                relative_path: "../../var/run/tailscale/tailscaled.sock".to_owned(),
                title: "Bad Note".to_owned(),
                content_sha256: sha256_hex(b"hi"),
                base_content_sha256: None,
                body_markdown: "hi".to_owned(),
                updated_at_ms: 1_060,
            },
            1_060,
        ),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierC,
            ..
        })
    ));

    // SyncWorkspace::from_saved_workspace strips Hyprland desktop_mapping cleanly.
    let saved_ws = SavedWorkspace {
        id: WorkspaceId::from_ulid(ulids.generate(1_007)),
        name: "studio".to_owned(),
        icon: Some("spark".to_owned()),
        assigned_profile_id: Some(profile_id),
        project_link: None,
        desktop_mapping: Some(DesktopMapping {
            display: Some("DP-1".to_owned()),
            slot: Some(2),
        }),
        cleanup_override: None,
        sort_key: "000001".to_owned(),
        hlc_ts: HlcTimestamp::new(1_000, 0, "dev_mbp").unwrap(),
    };
    let sync_ws = SyncWorkspace::from_saved_workspace(&saved_ws);
    let serialized = serde_json::to_string(&sync_ws).unwrap();
    assert!(!serialized.contains("DP-1"));
    assert!(!serialized.contains("desktop_mapping"));

    // Unsafe DeviceId path traversal rejected!
    assert!(matches!(
        DeviceId::new("../escape"),
        Err(SyncError::InvalidDeviceId(_))
    ));
    assert!(matches!(
        DeviceId::new("dev/slash"),
        Err(SyncError::InvalidDeviceId(_))
    ));
}

// ---------------------------------------------------------------------------
// 5. Mode 1 · Folder/Git Zero-Conflict Shards, Bundles & Store Roundtrip
// ---------------------------------------------------------------------------

#[test]
fn mode1_folder_zero_conflict_shards_bundles_and_sqlite_store_roundtrip() {
    let dir = TempDir::new().unwrap();
    let mut ulids = UlidGenerator::with_seed(0x5EED_1623);
    let profile_id = ProfileId::from_ulid(ulids.generate(1_000));
    let bm1_id = ulids.generate(1_001).to_string();
    let bm2_id = ulids.generate(1_002).to_string();
    let rl_id = ulids.generate(1_003).to_string();
    let shield_id = ulids.generate(1_004).to_string();

    let mbp_id = DeviceId::new("dev_mbp").unwrap();
    let rz_id = DeviceId::new("dev_rz").unwrap();
    let t_mbp = FolderTransport::open(dir.path(), mbp_id.clone()).unwrap();
    let t_rz = FolderTransport::open(dir.path(), rz_id.clone()).unwrap();

    let mut mbp = SyncEngine::new(mbp_id.clone(), folder_sync_config("mbp")).unwrap();
    let mut rz = SyncEngine::new(rz_id.clone(), folder_sync_config("rz")).unwrap();

    // Concurrent writes on both devices into the SAME shared folder!
    let mbp_op = mbp
        .upsert_bookmark(
            &bm1_id,
            sample_bookmark(profile_id, "https://archlinux.org/", "Arch Linux", "linux"),
            5_000,
        )
        .unwrap();
    let rl_body = "# Sync Architecture\nZero Git merge conflicts via device shards.\n";
    mbp.upsert_reading_item(
        &rl_id,
        SyncReadingItem {
            url: "https://omarchy.org/sync".to_owned(),
            canonical_url: "https://omarchy.org/sync".to_owned(),
            title: "Sync Architecture".to_owned(),
            site: "omarchy.org".to_owned(),
            author: None,
            relative_path: "sync-architecture.md".to_owned(),
            content_sha256: sha256_hex(rl_body.as_bytes()),
            base_content_sha256: None,
            body_markdown: Some(rl_body.to_owned()),
            status: ReadingStatus::Unread,
            scroll_pct_bps: 1000,
            word_count: 100,
            tags: vec!["sync".to_owned()],
            saved_at_ms: 5_010,
        },
        5_010,
    )
    .unwrap();
    mbp.publish_open_tabs(
        vec![sample_tab(
            "t1",
            "https://archlinux.org/",
            "Arch",
            Some("main"),
        )],
        5_020,
    )
    .unwrap();

    rz.upsert_bookmark(
        &bm2_id,
        sample_bookmark(profile_id, "https://tailscale.com/", "Tailscale", "net"),
        5_005,
    )
    .unwrap();
    rz.upsert_shield_override(
        &shield_id,
        SyncShieldOverride {
            host: "example.com".to_owned(),
            mode: ShieldMode::Off,
            allowed_hosts: vec![],
        },
        5_015,
    )
    .unwrap();

    // Foreign shard write strictly refused!
    assert!(matches!(
        t_rz.append_local_ops(std::slice::from_ref(&mbp_op)),
        Err(SyncError::ForeignShardWrite { .. })
    ));
    assert!(matches!(
        t_rz.append_ops_to_shard(&mbp_id, &[mbp_op]),
        Err(SyncError::ForeignShardWrite { .. })
    ));

    // Sync mbp -> rz -> mbp through the shared folder.
    let r1 = mbp.sync_folder(&t_mbp, 6_000).unwrap();
    assert_eq!(r1.ops_appended, 3);
    assert!(t_mbp.shard_path(&mbp_id).exists());
    assert!(!t_mbp.shard_path(&rz_id).exists());

    let r2 = rz.sync_folder(&t_rz, 6_010).unwrap();
    assert_eq!(r2.ops_appended, 2);
    assert_eq!(r2.shards_scanned, 2);
    assert!(t_rz.shard_path(&rz_id).exists());

    let _ = mbp.sync_folder(&t_mbp, 6_020).unwrap();

    // Both shards are strictly disjoint files under `<sync_dir>/devices/<device_id>.jsonl`!
    assert_eq!(
        t_mbp.list_shard_devices().unwrap(),
        vec![mbp_id.clone(), rz_id.clone()]
    );
    assert_eq!(mbp.state(), rz.state());
    assert!(
        dir.path()
            .join("reading-list/sync-architecture.md")
            .exists()
    );

    // Repeated folder sync must NOT append duplicate lines to shard files.
    let r_dup = mbp.sync_folder(&t_mbp, 6_030).unwrap();
    assert_eq!(r_dup.ops_appended, 0);
    let mbp_shard_lines = std::fs::read_to_string(t_mbp.shard_path(&mbp_id))
        .unwrap()
        .lines()
        .count();
    assert_eq!(mbp_shard_lines, 3);

    // Plaintext & passphrase-encrypted bundle export/import roundtrip.
    let plain_path = dir.path().join("export-plain.omasium-sync");
    let enc_path = dir.path().join("export-secret.omasium-sync.enc");
    let bundle = mbp.build_bundle("bundle-001", 7_000).unwrap();
    export_bundle(&plain_path, &bundle, None).unwrap();
    export_bundle_with_kdf(&enc_path, &bundle, Some("correct-horse-battery"), 10_000).unwrap();

    // Tampered plaintext bundle fails checksum verification!
    let tampered_plain_path = dir.path().join("export-plain-tampered.omasium-sync");
    let raw_plain = std::fs::read_to_string(&plain_path).unwrap();
    let tampered_plain = raw_plain.replacen("Arch Linux", "Evil Linux", 1);
    std::fs::write(&tampered_plain_path, tampered_plain).unwrap();
    assert!(matches!(
        import_bundle(&tampered_plain_path, None),
        Err(SyncError::CryptoError(_))
    ));

    // Wrong passphrase or missing passphrase rejected!
    assert!(matches!(
        import_bundle(&enc_path, None),
        Err(SyncError::CryptoError(_))
    ));
    assert!(matches!(
        import_bundle(&enc_path, Some("wrong-passphrase")),
        Err(SyncError::CryptoError(_))
    ));

    // Encrypted wire file must not leak plaintext URLs.
    let raw_enc = std::fs::read_to_string(&enc_path).unwrap();
    assert!(!raw_enc.contains("https://archlinux.org/"));

    // Valid import into fresh device succeeds identically.
    let imported_plain = import_bundle(&plain_path, None).unwrap();
    let imported_enc = import_bundle(&enc_path, Some("correct-horse-battery")).unwrap();
    assert_eq!(imported_plain, imported_enc);

    let mut fresh = SyncEngine::new(
        DeviceId::new("dev_fresh").unwrap(),
        folder_sync_config("fresh"),
    )
    .unwrap();
    fresh.import_bundle_ops(&imported_enc, 7_100).unwrap();
    assert_eq!(fresh.state().live_bookmarks().unwrap().len(), 1); // mbp's local log had bm1

    // Persist converged mbp state into real SQLite `omasium_store::Store`!
    let mut store = Store::open_in_memory("dev_mbp").unwrap();
    let store_report = mbp.persist_to_store(&mut store).unwrap();
    assert_eq!(store_report.bookmarks_written, 2);
    assert_eq!(store_report.reading_items_written, 1);
    assert_eq!(store_report.shield_overrides_written, 1);
    store.check_integrity().unwrap();
    assert_eq!(store.list_bookmarks().unwrap().len(), 2);
    assert_eq!(store.list_reading_items().unwrap().len(), 1);
    assert_eq!(
        store
            .get_shield_override("example.com")
            .unwrap()
            .unwrap()
            .mode,
        ShieldMode::Off
    );
}

// ---------------------------------------------------------------------------
// 6. Mode 2 · Tailscale P2P, Headless Relay, Send Tab, Pull Workspace,
//    and One-Time Encrypted Profile Transfer
// ---------------------------------------------------------------------------

#[test]
fn mode2_tailscale_discovery_pairing_relay_actions_and_profile_transfer() {
    // 6a. Tailscale LocalAPI `/localapi/v0/status` discovery parser.
    let status_json = r#"{
        "Peer": {
            "nodekey:111": {
                "ID": "node-rz-01",
                "HostName": "rz",
                "DNSName": "rz.tailnet.ts.net.",
                "TailscaleIPs": ["100.64.0.2"],
                "Online": true,
                "Tags": ["tag:omasium-sync"]
            },
            "nodekey:222": {
                "ID": "node-pi-02",
                "HostName": "pi",
                "DNSName": "pi.tailnet.ts.net.",
                "TailscaleIPs": ["100.64.0.3"],
                "Online": true,
                "Tags": ["tag:omasium-relay"]
            }
        }
    }"#;
    let discovered = parse_tailscale_localapi_status(status_json).unwrap();
    let mock_disc = MockTailscaleDiscovery::new(discovered);
    let peers_found = mock_disc.discover_peers().unwrap();
    assert_eq!(peers_found.len(), 2);
    assert_eq!(peers_found[0].host_name, "pi");
    assert!(peers_found[0].is_relay);
    assert_eq!(peers_found[1].host_name, "rz");
    assert!(peers_found[1].advertises_omasium_sync);

    // 6b. Device identities, SAS verification, unpaired rejection, and mutual pairing.
    let mbp_id = DeviceId::new("dev_mbp").unwrap();
    let rz_id = DeviceId::new("dev_rz").unwrap();
    let pi_id = DeviceId::new("dev_pi_relay").unwrap();
    let stranger_id = DeviceId::new("dev_stranger").unwrap();

    let mbp_ident = DeviceIdentity::generate(
        mbp_id.clone(),
        "mbp",
        "node-mbp-00",
        Some("100.64.0.1".to_owned()),
        false,
    )
    .unwrap();
    let rz_ident = DeviceIdentity::generate(
        rz_id.clone(),
        "rz",
        "node-rz-01",
        Some("100.64.0.2".to_owned()),
        false,
    )
    .unwrap();
    let pi_ident = DeviceIdentity::generate(
        pi_id.clone(),
        "pi",
        "node-pi-02",
        Some("100.64.0.3".to_owned()),
        true,
    )
    .unwrap();
    let stranger_ident = DeviceIdentity::generate(
        stranger_id.clone(),
        "stranger",
        "node-stranger-99",
        Some("100.64.0.99".to_owned()),
        false,
    )
    .unwrap();

    let mut mbp_peers = PeerRegistry::new();
    let mut rz_peers = PeerRegistry::new();

    // Wrong SAS rejected!
    assert!(matches!(
        mbp_peers.pair_peer(
            &mbp_ident,
            rz_ident.descriptor(),
            "wrong-sas-words-here-now-fail",
            1_000
        ),
        Err(SyncError::SasMismatch { .. })
    ));

    // Unpaired peer rejected before pairing!
    let hlc = HlcTimestamp::new(1_000, 0, "dev_mbp").unwrap();
    assert!(matches!(
        send_tab(
            &mbp_ident,
            &mbp_peers,
            rz_id.clone(),
            "pkt-0",
            "https://example.com/",
            "Example",
            None,
            false,
            1_000,
            hlc.clone(),
        ),
        Err(SyncError::UnpairedPeer(_))
    ));

    // Pair mbp <-> rz mutually, and authorize both on headless relay `pi`.
    pair_mutually(&mbp_ident, &mut mbp_peers, &rz_ident, &mut rz_peers, 1_100);

    let relay_dir = TempDir::new().unwrap();
    let mut pi_relay = HeadlessRelay::open_dir(pi_ident, relay_dir.path()).unwrap();
    let sas_mbp_pi = compute_sas(
        &mbp_ident.public_key_bytes(),
        &pi_relay.identity().public_key_bytes(),
    );
    let sas_rz_pi = compute_sas(
        &rz_ident.public_key_bytes(),
        &pi_relay.identity().public_key_bytes(),
    );
    pi_relay
        .authorize_peer(mbp_ident.descriptor(), &sas_mbp_pi, 1_100)
        .unwrap();
    pi_relay
        .authorize_peer(rz_ident.descriptor(), &sas_rz_pi, 1_100)
        .unwrap();
    // Relay rejects unpaired stranger!
    assert!(matches!(
        pi_relay.pull_segments(&stranger_id, 0),
        Err(SyncError::UnpairedPeer(_))
    ));

    // 6c. Sleeping-laptop async sync + Send Tab + Open Tabs via HeadlessRelay (`pi`).
    let mut ulids = UlidGenerator::with_seed(0x5EED_1623);
    let profile_id = ProfileId::from_ulid(ulids.generate(2_000));
    let ws_shell_id = WorkspaceId::from_ulid(ulids.generate(2_001));

    let ts_cfg_mbp = SyncConfig {
        mode: SyncMode::Tailscale,
        device_name: Some("mbp".to_owned()),
        ..Default::default()
    };
    let ts_cfg_rz = SyncConfig {
        device_name: Some("rz".to_owned()),
        ..ts_cfg_mbp.clone()
    };

    let mut mbp_engine = SyncEngine::new(mbp_id.clone(), ts_cfg_mbp).unwrap();
    let mut rz_engine = SyncEngine::new(rz_id.clone(), ts_cfg_rz).unwrap();

    mbp_engine
        .upsert_workspace(
            ws_shell_id.as_ulid().to_string(),
            SyncWorkspace {
                name: "shell".to_owned(),
                icon: Some("terminal".to_owned()),
                assigned_profile_id: Some(profile_id),
                project_link: None,
                cleanup_override: None,
                sort_key: "000001".to_owned(),
            },
            2_000,
        )
        .unwrap();
    mbp_engine
        .upsert_pin(
            ulids.generate(2_002).to_string(),
            SyncPin {
                is_global: false,
                scope: Some(SavedScope::Workspace(ws_shell_id)),
                folder_id: None,
                profile_id,
                title: "Omasium Repo".to_owned(),
                home_url: "https://github.com/bowerbird-si/omarchy-browser".to_owned(),
                current_url: "https://github.com/bowerbird-si/omarchy-browser/pulls".to_owned(),
                sort_key: "000001".to_owned(),
            },
            2_010,
        )
        .unwrap();
    mbp_engine
        .publish_open_tabs(
            vec![
                sample_tab("t1", "https://docs.rs/ring", "ring docs", Some("shell")),
                sample_tab("t2", "https://crates.io/", "crates.io", Some("shell")),
            ],
            2_020,
        )
        .unwrap();

    let shared_key = SyncMasterKey::generate().unwrap();
    let mbp_ring = KeyRing::new(
        "tailnet-vault",
        shared_key.clone(),
        CipherSuite::ChaCha20Poly1305,
    )
    .unwrap();
    let rz_ring = KeyRing::new("tailnet-vault", shared_key, CipherSuite::ChaCha20Poly1305).unwrap();

    // mbp pushes encrypted ops to `pi` while `rz` is asleep!
    let cursor = mbp_engine
        .push_to_headless_relay(&mbp_ident, &mbp_ring, &mut pi_relay, 0, 2_030)
        .unwrap();
    assert_eq!(cursor, Some(1));

    // Private tab and file:// URL strictly refused in send_tab!
    assert!(matches!(
        send_tab(
            &mbp_ident,
            &mbp_peers,
            rz_id.clone(),
            "pkt-priv",
            "https://private.example/",
            "Priv",
            None,
            true,
            2_040,
            hlc.clone(),
        ),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierC,
            ..
        })
    ));
    assert!(matches!(
        send_tab(
            &mbp_ident,
            &mbp_peers,
            rz_id.clone(),
            "pkt-file",
            "file:///etc/hosts",
            "Hosts",
            None,
            false,
            2_040,
            hlc.clone(),
        ),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierC,
            ..
        })
    ));

    // Clean SendTabPacket queued on headless relay for sleeping `rz`.
    let sent_pkt = send_tab(
        &mbp_ident,
        &mbp_peers,
        rz_id.clone(),
        "pkt-1",
        "https://docs.rs/ring/latest/ring/",
        "ring - Rust",
        Some("shell".to_owned()),
        false,
        2_050,
        hlc,
    )
    .unwrap();
    pi_relay
        .enqueue_inbox(
            mbp_id.clone(),
            rz_id.clone(),
            RelayInboxPayload::SendTab(sent_pkt.clone()),
            2_050,
        )
        .unwrap();

    // Queue mbp's open tabs snapshot on relay.
    let mbp_tab_snap = DeviceTabSnapshot {
        device_id: mbp_id.clone(),
        device_name: "mbp".to_owned(),
        updated_at_ms: 2_060,
        tabs: vec![sample_tab(
            "t1",
            "https://docs.rs/ring",
            "ring docs",
            Some("shell"),
        )],
    };
    pi_relay
        .enqueue_inbox(
            mbp_id.clone(),
            rz_id.clone(),
            RelayInboxPayload::OpenTabsSnapshot(mbp_tab_snap),
            2_060,
        )
        .unwrap();

    // Simulate `rz` waking up after `mbp` sleeps (and verify relay persistence reload
    // restores BOTH queued segments/inboxes AND authorized paired peers without re-pairing!).
    let pi_ident_reload = DeviceIdentity::generate(
        pi_id,
        "pi",
        "node-pi-02",
        Some("100.64.0.3".to_owned()),
        true,
    )
    .unwrap();
    let mut reloaded_relay = HeadlessRelay::open_dir(pi_ident_reload, relay_dir.path()).unwrap();
    assert!(reloaded_relay.peers().is_paired(&rz_id));
    assert!(reloaded_relay.peers().is_paired(&mbp_id));

    let (new_cursor, summary) = rz_engine
        .pull_from_headless_relay(&rz_ring, &reloaded_relay, 0, 2_200)
        .unwrap();
    assert_eq!(new_cursor, 1);
    assert_eq!(summary.applied, 3);
    assert_eq!(mbp_engine.state(), rz_engine.state());

    // rz drains inbox: verifies SendTabPacket + populates OtherDevicesRegistry without overwriting local tabs.
    let inbox = reloaded_relay.fetch_inbox(&rz_id, 0).unwrap();
    assert_eq!(inbox.len(), 2);
    let mut other_devices = OtherDevicesRegistry::new();
    let mut received_send_tabs = Vec::new();
    for msg in &inbox {
        match &msg.payload {
            RelayInboxPayload::SendTab(pkt) => {
                pkt.verify(&rz_id, &rz_peers).unwrap();
                received_send_tabs.push(pkt.clone());
            }
            RelayInboxPayload::OpenTabsSnapshot(snap) => {
                other_devices
                    .update_from_peer(&rz_id, &rz_peers, snap.clone())
                    .unwrap();
            }
            _ => {}
        }
    }
    assert_eq!(received_send_tabs.len(), 1);
    assert_eq!(
        received_send_tabs[0].url,
        "https://docs.rs/ring/latest/ring/"
    );
    assert_eq!(other_devices.tabs_on_device(&mbp_id).unwrap().len(), 1);
    assert_eq!(reloaded_relay.ack_inbox(&rz_id, 2).unwrap(), 2);

    // 6d. PullWorkspaceRequest -> PullWorkspaceResponse (clean tabs & pins only).
    let pull_req = PullWorkspaceRequest::create_signed(
        &rz_ident,
        mbp_id.clone(),
        "req-shell-1",
        "shell",
        2_300,
    )
    .unwrap();
    let pull_resp = PullWorkspaceResponse::fulfill(
        &mbp_ident,
        &mbp_peers,
        &pull_req,
        mbp_engine.state(),
        2_310,
    )
    .unwrap();
    pull_resp.verify(&rz_id, &rz_peers).unwrap();
    assert_eq!(pull_resp.tabs.len(), 2);
    assert_eq!(pull_resp.pins.len(), 1);

    // 6e. One-Time Encrypted ProfileTransferBundle (Tier B allowed ONLY here with confirmation!).
    let tier_b_items = vec![
        ProfileTransferItem {
            kind: DataArtifactKind::Cookies,
            key: "cookies/github.com".to_owned(),
            data: b"session_cookie_blob_bytes".to_vec(),
        },
        ProfileTransferItem {
            kind: DataArtifactKind::SiteStorage,
            key: "local_storage/linear.app".to_owned(),
            data: b"{\"theme\":\"dark\"}".to_vec(),
        },
    ];

    // Without explicit user confirmation -> refused!
    assert!(matches!(
        ProfileTransferBundle::seal(
            &mbp_ident,
            &mbp_peers,
            rz_id.clone(),
            "xfer-1",
            "Main",
            tier_b_items.clone(),
            true,
            "ephemeral-6word-secret-9921",
            3_000,
            60_000,
            false,
        ),
        Err(SyncError::TransferNotConfirmed)
    ));

    // Mixing ANY Tier-C item -> hard-refused even with user_confirmed = true!
    let mut bad_items = tier_b_items.clone();
    bad_items.push(ProfileTransferItem {
        kind: DataArtifactKind::VaultCredential,
        key: "vault/master".to_owned(),
        data: b"secret".to_vec(),
    });
    assert!(matches!(
        ProfileTransferBundle::seal(
            &mbp_ident,
            &mbp_peers,
            rz_id.clone(),
            "xfer-bad",
            "Main",
            bad_items,
            true,
            "ephemeral-6word-secret-9921",
            3_000,
            60_000,
            true,
        ),
        Err(SyncError::BoundaryViolation {
            tier: TrustTier::TierC,
            ..
        })
    ));

    // Valid sealed one-time encrypted bundle.
    let secret = "ephemeral-6word-secret-9921";
    let bundle = ProfileTransferBundle::seal(
        &mbp_ident,
        &mbp_peers,
        rz_id.clone(),
        "xfer-good",
        "Main",
        tier_b_items,
        true,
        secret,
        3_000,
        60_000, // expires at 63_000
        true,
    )
    .unwrap();
    assert_eq!(bundle.dbsc_warning, DEFAULT_DBSC_WARNING);

    // Wire serialization must not leak cookie bytes!
    let wire_xfer = serde_json::to_string(&bundle).unwrap();
    assert!(!wire_xfer.contains("session_cookie_blob_bytes"));

    let mut nonces = ConsumedNonceRegistry::new();

    // Receiver without user confirmation -> refused!
    assert!(matches!(
        bundle.open(&rz_id, &rz_peers, secret, 10_000, false, &mut nonces),
        Err(SyncError::TransferNotConfirmed)
    ));

    // Wrong pairing secret -> refused!
    assert!(matches!(
        bundle.open(&rz_id, &rz_peers, "wrong-secret", 10_000, true, &mut nonces),
        Err(SyncError::CryptoError(_))
    ));

    // Expired bundle (now_ms = 63_001 > 63_000) -> refused!
    assert!(matches!(
        bundle.open(&rz_id, &rz_peers, secret, 63_001, true, &mut nonces),
        Err(SyncError::BundleExpired {
            expires_at_ms: 63_000,
            now_ms: 63_001
        })
    ));

    // Tampering with expiry timestamp fails signature/AAD check!
    let mut tampered_expiry = bundle.clone();
    tampered_expiry.expires_at_ms = 999_999;
    assert!(matches!(
        tampered_expiry.open(&rz_id, &rz_peers, secret, 10_000, true, &mut nonces),
        Err(SyncError::CryptoError(_))
    ));

    // Valid open succeeds before expiry!
    let opened = bundle
        .open(&rz_id, &rz_peers, secret, 10_000, true, &mut nonces)
        .unwrap();
    assert_eq!(opened.profile_name, "Main");
    assert!(opened.quiescent_source_verified);
    assert_eq!(opened.items.len(), 2);
    assert_eq!(opened.items[0].data, b"session_cookie_blob_bytes");

    // Replaying the EXACT same single-use bundle is rejected with NonceReused!
    assert!(matches!(
        bundle.open(&rz_id, &rz_peers, secret, 10_001, true, &mut nonces),
        Err(SyncError::NonceReused(_))
    ));

    // 6f. Unpairing immediately revokes peer authentication.
    assert!(rz_peers.unpair_peer(&mbp_id));
    assert!(matches!(
        sent_pkt.verify(&rz_id, &rz_peers),
        Err(SyncError::UnpairedPeer(_))
    ));
    let _ = stranger_ident;
}

// ---------------------------------------------------------------------------
// 7. Mode 3 · Bowerbird Account Zero-Knowledge E2EE, AAD Tamper Rejection,
//    Key Rotation Epochs, and Zero-Plaintext-Leak Assertion
// ---------------------------------------------------------------------------

#[test]
fn mode3_bowerbird_e2ee_roundtrip_aad_tamper_rotation_and_zero_plaintext_leak() {
    let mut ulids = UlidGenerator::with_seed(0x5EED_1623);
    let profile_id = ProfileId::from_ulid(ulids.generate(5_000));

    // 7a. Recovery string + passphrase wrapping roundtrip + Debug redaction.
    let master_k1 = SyncMasterKey::generate().unwrap();
    assert_eq!(format!("{master_k1:?}"), "SyncMasterKey([REDACTED])");
    let rk_str = master_k1.to_recovery_string();
    let parsed_k1 = SyncMasterKey::from_recovery_string(&rk_str).unwrap();
    assert_eq!(master_k1.as_bytes(), parsed_k1.as_bytes());
    // Corrupting checksum fails!
    let mut bad_rk = rk_str.clone();
    bad_rk.pop();
    bad_rk.push(if rk_str.ends_with('0') { '1' } else { '0' });
    assert!(SyncMasterKey::from_recovery_string(&bad_rk).is_err());

    let wrapped = wrap_master_key(
        "vault-alpha",
        &master_k1,
        "my-strong-sync-passphrase",
        CipherSuite::Aes256Gcm,
        10_000,
    )
    .unwrap();
    assert!(unwrap_master_key(&wrapped, "wrong-passphrase").is_err());
    let unwrapped = unwrap_master_key(&wrapped, "my-strong-sync-passphrase").unwrap();
    assert_eq!(unwrapped.as_bytes(), master_k1.as_bytes());

    // 7b. Test both ChaCha20-Poly1305 and AES-256-GCM AEAD envelopes + AAD tamper + zero leak.
    let secret_url = "https://internal.corp.example/project-apollo-secret-roadmap";
    let secret_title = "Apollo Launch Confidential Plan";
    let secret_tags = "confidential/board/q4-launch";
    let secret_note_body = "Private CEO launch notes: acquire moonbase alpha.";

    let mbp_id = DeviceId::new("dev_mbp").unwrap();
    let rz_id = DeviceId::new("dev_rz").unwrap();
    let lost_id = DeviceId::new("dev_lost_laptop").unwrap();

    for suite in [CipherSuite::ChaCha20Poly1305, CipherSuite::Aes256Gcm] {
        let ring_a = KeyRing::new("vault-alpha", master_k1.clone(), suite).unwrap();
        let cfg = SyncConfig {
            mode: SyncMode::Bowerbird,
            ..Default::default()
        };
        let mut engine = SyncEngine::new(mbp_id.clone(), cfg).unwrap();

        let op1 = engine
            .upsert_bookmark(
                ulids.generate(5_010).to_string(),
                sample_bookmark(profile_id, secret_url, secret_title, secret_tags),
                10_000,
            )
            .unwrap();
        let op2 = engine
            .upsert_note(
                ulids.generate(5_011).to_string(),
                SyncNote {
                    scope_kind: NoteScopeKind::Page,
                    canonical_url: Some(secret_url.to_owned()),
                    pin_id: None,
                    workspace_id: None,
                    relative_path: "apollo.md".to_owned(),
                    title: secret_title.to_owned(),
                    content_sha256: sha256_hex(secret_note_body.as_bytes()),
                    base_content_sha256: None,
                    body_markdown: secret_note_body.to_owned(),
                    updated_at_ms: 10_010,
                },
                10_010,
            )
            .unwrap();

        let env =
            EncryptedEnvelope::seal_ops(&ring_a, mbp_id.clone(), 1, &[op1.clone(), op2.clone()])
                .unwrap();

        // ZERO-PLAINTEXT-LEAK ASSERTION on wire JSON!
        let wire_json = serde_json::to_string(&env).unwrap();
        for forbidden in [
            secret_url,
            "project-apollo",
            secret_title,
            secret_tags,
            secret_note_body,
            "moonbase",
        ] {
            assert!(
                !wire_json.contains(forbidden),
                "plaintext sentinel '{forbidden}' leaked into EncryptedEnvelope wire JSON!"
            );
        }

        // Valid decryption roundtrips identically.
        let opened = env.open_ops(&ring_a).unwrap();
        assert_eq!(opened, vec![op1, op2]);

        // Wrong master key rejected!
        let wrong_ring =
            KeyRing::new("vault-alpha", SyncMasterKey::generate().unwrap(), suite).unwrap();
        assert!(matches!(
            env.open_ops(&wrong_ring),
            Err(SyncError::CryptoError(_))
        ));

        // Exhaustive AAD + ciphertext + nonce + salt tamper rejection!
        let mut t_vault = env.clone();
        t_vault.header.vault_id = "vault-evil".to_owned();
        assert!(t_vault.open_ops(&ring_a).is_err());

        let mut t_dev = env.clone();
        t_dev.header.device_id = rz_id.clone();
        assert!(t_dev.open_ops(&ring_a).is_err());

        let mut t_seq = env.clone();
        t_seq.header.seq = 999;
        assert!(t_seq.open_ops(&ring_a).is_err());

        let mut t_ver = env.clone();
        t_ver.header.schema_version = 2;
        assert!(t_ver.open_ops(&ring_a).is_err());

        let mut t_epoch = env.clone();
        t_epoch.header.key_epoch = 2;
        assert!(t_epoch.open_ops(&ring_a).is_err());

        let mut t_suite = env.clone();
        t_suite.header.cipher_suite = match suite {
            CipherSuite::ChaCha20Poly1305 => CipherSuite::Aes256Gcm,
            CipherSuite::Aes256Gcm => CipherSuite::ChaCha20Poly1305,
        };
        assert!(t_suite.open_ops(&ring_a).is_err());

        let mut t_kind = env.clone();
        t_kind.header.payload_kind = EnvelopePayloadKind::ContentBlob;
        assert!(t_kind.open_ops(&ring_a).is_err());

        // Flip 1 bit of ciphertext.
        let mut ct_bytes = B64.decode(&env.ciphertext_b64).unwrap();
        ct_bytes[0] ^= 0x01;
        let mut t_ct = env.clone();
        t_ct.ciphertext_b64 = B64.encode(&ct_bytes);
        assert!(t_ct.open_ops(&ring_a).is_err());

        // Flip 1 bit of nonce.
        let mut nonce_bytes = B64.decode(&env.nonce_b64).unwrap();
        nonce_bytes[0] ^= 0x80;
        let mut t_nonce = env.clone();
        t_nonce.nonce_b64 = B64.encode(&nonce_bytes);
        assert!(t_nonce.open_ops(&ring_a).is_err());

        // Flip 1 bit of HKDF salt.
        let mut salt_bytes = B64.decode(&env.salt_b64).unwrap();
        salt_bytes[0] ^= 0x40;
        let mut t_salt = env.clone();
        t_salt.salt_b64 = B64.encode(&salt_bytes);
        assert!(t_salt.open_ops(&ring_a).is_err());
    }

    // 7c. Full BowerbirdRelay zero-knowledge sync + device revocation + key rotation epoch + wipe.
    let mut relay = BowerbirdRelay::new();
    relay
        .register_device("vault-prod", mbp_id.clone(), 1_000)
        .unwrap();
    relay
        .register_device("vault-prod", rz_id.clone(), 1_000)
        .unwrap();
    relay
        .register_device("vault-prod", lost_id.clone(), 1_000)
        .unwrap();

    let epoch1_key = SyncMasterKey::generate().unwrap();
    let mut mbp_client = BowerbirdClient::new(
        "https://sync.bowerbird.si",
        mbp_id.clone(),
        KeyRing::new(
            "vault-prod",
            epoch1_key.clone(),
            CipherSuite::ChaCha20Poly1305,
        )
        .unwrap(),
    );
    let mut rz_client = BowerbirdClient::new(
        "https://sync.bowerbird.si",
        rz_id.clone(),
        KeyRing::new(
            "vault-prod",
            epoch1_key.clone(),
            CipherSuite::ChaCha20Poly1305,
        )
        .unwrap(),
    );
    let mut lost_client = BowerbirdClient::new(
        "https://sync.bowerbird.si",
        lost_id.clone(),
        KeyRing::new("vault-prod", epoch1_key, CipherSuite::ChaCha20Poly1305).unwrap(),
    );

    let bb_cfg = SyncConfig {
        mode: SyncMode::Bowerbird,
        ..Default::default()
    };
    let mut mbp_eng = SyncEngine::new(mbp_id.clone(), bb_cfg.clone()).unwrap();
    let mut rz_eng = SyncEngine::new(rz_id.clone(), bb_cfg).unwrap();

    // Epoch 1 write on mbp.
    mbp_eng
        .upsert_bookmark(
            ulids.generate(6_001).to_string(),
            sample_bookmark(profile_id, secret_url, secret_title, secret_tags),
            20_000,
        )
        .unwrap();
    let mut mbp_pushed_seq = 0;
    let mut rz_pushed_seq = 0;
    mbp_eng
        .sync_bowerbird(&mut mbp_client, &mut relay, &mut mbp_pushed_seq, 20_010)
        .unwrap();

    // Verify zero plaintext anywhere inside BowerbirdRelay storage!
    let relay_dump = relay.dump_raw_vault_wire_json("vault-prod").unwrap();
    assert!(!relay_dump.contains(secret_url));
    assert!(!relay_dump.contains(secret_title));
    assert!(!relay_dump.contains(secret_tags));

    // Lost laptop gets revoked -> mbp rotates vault to epoch 2 and shares epoch 2 key with rz!
    let new_epoch = mbp_client
        .revoke_device_and_rotate(&mut relay, &lost_id)
        .unwrap();
    assert_eq!(new_epoch, 2);
    let epoch2_key = mbp_client.keyring.key_for_epoch(2).unwrap().clone();
    rz_client.keyring.install_epoch_key(2, epoch2_key).unwrap();

    // Revoked device is immediately rejected by relay.
    assert!(matches!(
        lost_client.pull_ops(&relay),
        Err(SyncError::UnpairedPeer(_))
    ));

    // Epoch 2 write on mbp.
    let epoch2_bm_id = ulids.generate(6_002).to_string();
    mbp_eng
        .upsert_bookmark(
            &epoch2_bm_id,
            sample_bookmark(
                profile_id,
                "https://post-rotation.example/vault",
                "Post-Rotation Secret",
                "epoch2",
            ),
            21_000,
        )
        .unwrap();
    mbp_eng
        .sync_bowerbird(&mut mbp_client, &mut relay, &mut mbp_pushed_seq, 21_010)
        .unwrap();

    // Even if the revoked laptop intercepts the raw epoch-2 envelope off the wire,
    // its epoch-1 keyring CANNOT decrypt it!
    let all_envelopes = relay.pull_envelopes("vault-prod", &rz_id, 0).unwrap();
    assert_eq!(all_envelopes.len(), 2);
    assert_eq!(all_envelopes[0].envelope.header.key_epoch, 1);
    assert_eq!(all_envelopes[1].envelope.header.key_epoch, 2);
    assert!(matches!(
        all_envelopes[1].envelope.open_ops(&lost_client.keyring),
        Err(SyncError::CryptoError(_))
    ));

    // Legitimate `rz` decrypts BOTH epoch 1 and epoch 2 and converges identically with `mbp`!
    rz_eng
        .sync_bowerbird(&mut rz_client, &mut relay, &mut rz_pushed_seq, 21_020)
        .unwrap();
    assert_eq!(mbp_eng.state(), rz_eng.state());
    assert_eq!(rz_eng.state().live_bookmarks().unwrap().len(), 2);

    // `omasium sync wipe-remote` erases all remote ciphertext cleanly!
    let wiped = mbp_client.wipe_remote(&mut relay);
    assert_eq!(wiped, 2);
    assert_eq!(relay.envelope_count("vault-prod"), 0);
}

// ---------------------------------------------------------------------------
// 8. Exact Wall-Clock HLC Tie-Breaking & Linear vs Divergent Markdown Edits
// ---------------------------------------------------------------------------

#[test]
fn hlc_exact_wall_clock_tiebreak_and_linear_vs_divergent_markdown_bodies() {
    let mut ulids = UlidGenerator::with_seed(0x9999);
    let profile_id = ProfileId::from_ulid(ulids.generate(1_000));
    let bm_id = ulids.generate(1_001).to_string();
    let rl_id = ulids.generate(1_002).to_string();

    let mut mbp =
        SyncEngine::new(DeviceId::new("dev_mbp").unwrap(), folder_sync_config("mbp")).unwrap();
    let mut rz =
        SyncEngine::new(DeviceId::new("dev_rz").unwrap(), folder_sync_config("rz")).unwrap();

    // Exact same wall_ms = 50_000 on both devices editing the same bookmark title!
    let op_mbp = mbp
        .upsert_bookmark(
            &bm_id,
            sample_bookmark(profile_id, "https://tie.example/", "Title From MBP", "a"),
            50_000,
        )
        .unwrap();
    let op_rz = rz
        .upsert_bookmark(
            &bm_id,
            sample_bookmark(profile_id, "https://tie.example/", "Title From RZ", "b"),
            50_000,
        )
        .unwrap();

    // Deliver in opposite orders -> deterministic node_id tie-breaker (`dev_rz` > `dev_mbp`).
    mbp.apply_remote_op(&op_rz, 50_001).unwrap();
    rz.apply_remote_op(&op_mbp, 50_001).unwrap();
    assert_eq!(mbp.state(), rz.state());
    assert_eq!(
        mbp.state().live_bookmarks().unwrap()[0].title,
        "Title From RZ"
    );

    // Linear causal Markdown edits: v0 -> v1 -> v2 must produce ZERO conflict copies!
    let v0 = "Version 0";
    let v0_sha = sha256_hex(v0.as_bytes());
    let v1 = "Version 1";
    let v1_sha = sha256_hex(v1.as_bytes());
    let v2 = "Version 2";
    let v2_sha = sha256_hex(v2.as_bytes());

    let make_rl = |body: &str, sha: &str, base: Option<String>| SyncReadingItem {
        url: "https://linear.example/doc".to_owned(),
        canonical_url: "https://linear.example/doc".to_owned(),
        title: "Linear Doc".to_owned(),
        site: "linear.example".to_owned(),
        author: None,
        relative_path: "linear-doc.md".to_owned(),
        content_sha256: sha.to_owned(),
        base_content_sha256: base,
        body_markdown: Some(body.to_owned()),
        status: ReadingStatus::Reading,
        scroll_pct_bps: 5000,
        word_count: 10,
        tags: vec![],
        saved_at_ms: 60_000,
    };

    let rl_v0 = mbp
        .upsert_reading_item(&rl_id, make_rl(v0, &v0_sha, None), 60_000)
        .unwrap();
    rz.apply_remote_op(&rl_v0, 60_010).unwrap();

    let rl_v1 = rz
        .upsert_reading_item(&rl_id, make_rl(v1, &v1_sha, Some(v0_sha)), 60_020)
        .unwrap();
    mbp.apply_remote_op(&rl_v1, 60_030).unwrap();

    let rl_v2 = mbp
        .upsert_reading_item(&rl_id, make_rl(v2, &v2_sha, Some(v1_sha)), 60_040)
        .unwrap();
    rz.apply_remote_op(&rl_v2, 60_050).unwrap();

    assert_eq!(mbp.state(), rz.state());
    let items = mbp.state().live_reading_items().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].body_markdown.as_deref(), Some(v2));
    assert!(
        items[0].conflict_copies.is_empty(),
        "linear causal edits must not produce spurious conflict copies"
    );
}

#[test]
fn durable_sequence_restore_config_reload_and_complete_sqlite_materialization() {
    let dir = TempDir::new().unwrap();
    let mut ulids = UlidGenerator::with_seed(0x5EED_B00B);
    let profile_id = ProfileId::from_ulid(ulids.generate(1_000));
    let ws_id = WorkspaceId::from_ulid(ulids.generate(1_001));
    let ws_del_id = WorkspaceId::from_ulid(ulids.generate(1_002));
    let folder_parent_id = omasium_core::FolderId::from_ulid(ulids.generate(1_003));
    let folder_child_id = omasium_core::FolderId::from_ulid(ulids.generate(1_004));
    let pin_id = PinId::from_ulid(ulids.generate(1_005));
    let gpin_id = PinId::from_ulid(ulids.generate(1_006));
    let rl_id = ulids.generate(1_007);

    let dev_a = DeviceId::new("dev_alpha").unwrap();
    let dev_b = DeviceId::new("dev_beta").unwrap();
    let t_a = FolderTransport::open(dir.path(), dev_a.clone()).unwrap();
    let t_b = FolderTransport::open(dir.path(), dev_b.clone()).unwrap();

    let mut eng_a = SyncEngine::new(dev_a.clone(), folder_sync_config("alpha")).unwrap();
    let body_text = "# Durable CRDT Article\nContains unique_fts_token_wave_b for FTS5 search.\n";
    let body_sha = sha256_hex(body_text.as_bytes());

    eng_a
        .upsert_workspace(
            ws_id.as_ulid().to_string(),
            SyncWorkspace {
                name: "Research".to_owned(),
                icon: Some("flask".to_owned()),
                assigned_profile_id: Some(profile_id),
                project_link: Some(ProjectLink {
                    git_repo: Some("https://github.com/omacom/omasium".to_owned()),
                    t3_project: None,
                    dev_machine: Some("workstation".to_owned()),
                }),
                cleanup_override: None,
                sort_key: "000001".to_owned(),
            },
            10_000,
        )
        .unwrap();
    eng_a
        .upsert_workspace(
            ws_del_id.as_ulid().to_string(),
            SyncWorkspace {
                name: "Temp".to_owned(),
                icon: None,
                assigned_profile_id: Some(profile_id),
                project_link: None,
                cleanup_override: None,
                sort_key: "000002".to_owned(),
            },
            10_010,
        )
        .unwrap();
    eng_a
        .upsert_folder(
            folder_parent_id.as_ulid().to_string(),
            SyncFolder {
                scope: SavedScope::Workspace(ws_id),
                parent_folder_id: None,
                title: "Docs".to_owned(),
                kind: FolderKind::Pinned,
                collapsed: false,
                sort_key: "000001".to_owned(),
            },
            10_020,
        )
        .unwrap();
    eng_a
        .upsert_folder(
            folder_child_id.as_ulid().to_string(),
            SyncFolder {
                scope: SavedScope::Workspace(ws_id),
                parent_folder_id: Some(folder_parent_id),
                title: "Rust".to_owned(),
                kind: FolderKind::Pinned,
                collapsed: true,
                sort_key: "000002".to_owned(),
            },
            10_030,
        )
        .unwrap();
    eng_a
        .upsert_pin(
            pin_id.as_ulid().to_string(),
            SyncPin {
                is_global: false,
                scope: Some(SavedScope::Workspace(ws_id)),
                folder_id: Some(folder_child_id),
                profile_id,
                title: "Rust Book".to_owned(),
                home_url: "https://doc.rust-lang.org/book/".to_owned(),
                current_url: "https://doc.rust-lang.org/book/ch01-00-getting-started.html"
                    .to_owned(),
                sort_key: "000001".to_owned(),
            },
            10_040,
        )
        .unwrap();
    eng_a
        .upsert_pin(
            gpin_id.as_ulid().to_string(),
            SyncPin {
                is_global: true,
                scope: None,
                folder_id: None,
                profile_id,
                title: "Mail".to_owned(),
                home_url: "https://mail.example.org/".to_owned(),
                current_url: "https://mail.example.org/inbox".to_owned(),
                sort_key: "000001".to_owned(),
            },
            10_050,
        )
        .unwrap();
    eng_a
        .upsert_reading_item(
            rl_id.to_string(),
            SyncReadingItem {
                url: "https://example.org/wave-b".to_owned(),
                canonical_url: "https://example.org/wave-b".to_owned(),
                title: "Wave B Durability".to_owned(),
                site: "example.org".to_owned(),
                author: Some("Ada".to_owned()),
                relative_path: "wave-b.md".to_owned(),
                content_sha256: body_sha,
                base_content_sha256: None,
                body_markdown: Some(body_text.to_owned()),
                status: ReadingStatus::Unread,
                scroll_pct_bps: 0,
                word_count: 12,
                tags: vec!["sync".to_owned()],
                saved_at_ms: 10_060,
            },
            10_060,
        )
        .unwrap();

    let r1 = eng_a.sync_folder(&t_a, 10_100).unwrap();
    assert_eq!(r1.ops_appended, 7);
    assert_eq!(
        r1.ops_read, 0,
        "local shard ops must never be read as remote ops"
    );

    // Simulate full restart of Device A using persisted max sequence + restore_local_ops.
    let (local_ops, disk_max) =
        FolderTransport::read_device_shard_ops_readonly(dir.path(), &dev_a).unwrap();
    assert_eq!(disk_max, 7);
    let mut eng_a_restarted =
        SyncEngine::with_initial_sequence(dev_a.clone(), folder_sync_config("alpha"), disk_max)
            .unwrap();
    eng_a_restarted.restore_local_ops(&local_ops).unwrap();
    assert_eq!(eng_a_restarted.local_seq(), 7);

    // Hot-reload config must preserve sequence and state in place.
    eng_a_restarted.update_config(folder_sync_config("alpha-renamed"));
    assert_eq!(eng_a_restarted.local_seq(), 7);

    // Post-restart delete gets seq 8 and MUST append to disk!
    let del_op = eng_a_restarted
        .delete_entity(
            SyncCategory::Workspaces,
            ws_del_id.as_ulid().to_string(),
            Some("cleanup".to_owned()),
            11_000,
        )
        .unwrap();
    assert_eq!(del_op.seq, 8);
    let r2 = eng_a_restarted.sync_folder(&t_a, 11_100).unwrap();
    assert_eq!(r2.ops_appended, 1);
    assert_eq!(r2.ops_read, 0);

    // Device B pulls all 8 ops from A, then sends a metadata-only update with empty body
    // for the reading item — which must NOT wipe out the Markdown body in CRDT or FTS5!
    let mut eng_b = SyncEngine::new(dev_b.clone(), folder_sync_config("beta")).unwrap();
    let rb = eng_b.sync_folder(&t_b, 11_200).unwrap();
    assert_eq!(rb.ops_read, 8);

    let mut store_b = Store::open_in_memory("dev_beta").unwrap();
    let report_b = eng_b.persist_to_store(&mut store_b).unwrap();
    assert_eq!(report_b.workspaces_written, 2);
    assert_eq!(report_b.folders_written, 2);
    assert_eq!(report_b.pins_written, 2);
    assert_eq!(report_b.reading_items_written, 1);

    // Set a device-local Hyprland desktop mapping on store_b and verify subsequent sync preserves it!
    store_b
        .connection_mut()
        .execute(
            "UPDATE workspaces SET desktop_display = 'DP-1', desktop_slot = 4 WHERE id = ?1",
            rusqlite::params![ws_id.as_ulid().to_string()],
        )
        .unwrap();

    // Metadata-only update with empty body_markdown from Device B.
    eng_b
        .upsert_reading_item(
            rl_id.to_string(),
            SyncReadingItem {
                url: "https://example.org/wave-b".to_owned(),
                canonical_url: "https://example.org/wave-b".to_owned(),
                title: "Wave B Durability".to_owned(),
                site: "example.org".to_owned(),
                author: Some("Ada".to_owned()),
                relative_path: "wave-b.md".to_owned(),
                content_sha256: String::new(),
                base_content_sha256: None,
                body_markdown: Some(String::new()),
                status: ReadingStatus::Reading,
                scroll_pct_bps: 4200,
                word_count: 12,
                tags: vec!["sync".to_owned(), "verified".to_owned()],
                saved_at_ms: 10_060,
            },
            12_000,
        )
        .unwrap();
    eng_b.persist_to_store(&mut store_b).unwrap();

    let snap_b = store_b.load_session_snapshot().unwrap();
    assert_eq!(
        snap_b.workspaces.len(),
        1,
        "deleted workspace must be tombstoned"
    );
    assert_eq!(snap_b.workspaces[0].name, "Research");
    assert_eq!(snap_b.workspaces[0].icon.as_deref(), Some("flask"));
    assert_eq!(
        snap_b.workspaces[0].desktop_mapping,
        Some(DesktopMapping {
            display: Some("DP-1".to_owned()),
            slot: Some(4),
        }),
        "device-local Hyprland mapping must survive CRDT workspace merge"
    );
    assert_eq!(snap_b.folders.len(), 2);
    assert_eq!(snap_b.pins.len(), 1);
    assert_eq!(snap_b.pins[0].folder_id, Some(folder_child_id));
    assert_eq!(snap_b.global_pins.len(), 1);
    assert_eq!(snap_b.global_pins[0].title, "Mail");

    // Verify FTS5 reading_list body survived the empty-body metadata update!
    let hits = store_b
        .search_reading_list("unique_fts_token_wave_b", 10)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, rl_id);
    assert_eq!(
        store_b.get_reading_item_body(rl_id).unwrap().as_deref(),
        Some(body_text)
    );
    let items = store_b.list_reading_items().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].status, ReadingStatus::Reading);
    store_b.check_integrity().unwrap();
}

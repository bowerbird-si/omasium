use omasium_core::{
    BrowserConfig, BrowserState, ColdFolderRestoreSpec, ColdPinSpec, DesktopMapping, FakeClock,
    FolderKind, OpenTabOptions, OrgScope, ProjectLink, SplitAxis, SplitOptions, SplitPane,
    TabLifecycleTier, UlidGenerator,
};
use omasium_engine::FakeEngine;
use omasium_store::{
    BookmarkRecord, DownloadRecord, DownloadState, HlcClock, HlcTimestamp, Migration,
    NoteMetaRecord, NoteScopeKind, ReadingItemRecord, ReadingStatus, ShieldMode,
    ShieldOverrideRecord, SitePermissionDecision, Store, StoreError, VisitedHistoryRecord,
};
use rusqlite::TransactionBehavior;
use std::sync::Arc;
use tempfile::TempDir;

#[test]
fn wal_mode_foreign_keys_sync_ready_schema_and_fts5_tables() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("omasium.sqlite");
    let store = Store::open(&db_path, "mbp").unwrap();

    assert_eq!(store.journal_mode().unwrap().to_ascii_lowercase(), "wal");
    assert!(store.foreign_keys_enabled().unwrap());
    store.check_integrity().unwrap();
    let migrations = store.applied_migrations().unwrap();
    assert_eq!(migrations.len(), 3);
    assert_eq!(migrations[0].version, 1);
    assert_eq!(migrations[1].version, 2);
    assert_eq!(migrations[2].version, 3);

    // Verify all required syncable tables have ULID `id`, `hlc_ts`, and `deleted_at`.
    let syncable_tables = [
        "profiles",
        "workspaces",
        "windows",
        "tabs",
        "pins",
        "folders",
        "global_pins",
        "split_pairs",
        "bookmarks",
        "reading_list",
        "notes_meta",
        "shield_overrides",
        "downloads",
    ];
    for table in syncable_tables {
        let mut stmt = store
            .connection()
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(cols.contains(&"id".to_owned()), "{table} missing id");
        assert!(
            cols.contains(&"hlc_ts".to_owned()),
            "{table} missing hlc_ts"
        );
        assert!(
            cols.contains(&"deleted_at".to_owned()),
            "{table} missing deleted_at"
        );
    }

    // Verify all 3 FTS5 virtual tables exist.
    for fts in ["visited_fts", "reading_fts", "notes_fts"] {
        let sql: String = store
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [fts],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            sql.to_ascii_lowercase().contains("using fts5"),
            "{fts} must be an FTS5 virtual table"
        );
    }
}

#[test]
fn hlc_clock_monotonicity_skew_and_remote_merge() {
    let mut mbp = HlcClock::new("mbp").unwrap();
    let mut rz = HlcClock::new("rz").unwrap();

    let t1 = mbp.tick(1_797_465_600_000);
    let t2 = mbp.tick(1_797_465_600_000); // identical physical time -> counter increments
    let t3 = mbp.tick(1_797_465_590_000); // backward clock skew -> remains strictly monotonic!
    assert!(t1 < t2);
    assert!(t2 < t3);
    assert!(t1.to_canonical_string() < t2.to_canonical_string());
    assert!(t2.to_canonical_string() < t3.to_canonical_string());
    assert_eq!(HlcTimestamp::parse(&t3.to_canonical_string()).unwrap(), t3);

    // Remote timestamp ahead of local clock pulls local HLC forward cleanly.
    let remote_future = rz.tick(1_797_465_700_000);
    let merged = mbp.receive(&remote_future, 1_797_465_600_000);
    assert!(merged > remote_future);
    assert!(merged > t3);
    assert_eq!(merged.wall_ms, remote_future.wall_ms);
    assert_eq!(merged.node_id, "mbp");
}

#[test]
fn ordered_session_snapshot_round_trip_excludes_private_loans_and_grants() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("session.sqlite");
    let clock = Arc::new(FakeClock::default());
    let mut state = BrowserState::with_clock(clock.clone());
    let mut engine = FakeEngine::new();

    // Build rich multi-profile, multi-workspace, pinned-folder, split, and Private state.
    let main_id = state.default_profile_id();
    let studio_id = state.create_profile("Studio").unwrap();

    let ws_shell = state
        .create_workspace(
            "shell",
            None,
            Some(ProjectLink {
                git_repo: Some("~/Projects/shell".into()),
                t3_project: Some("shell".into()),
                dev_machine: Some("mbp".into()),
            }),
            Some(DesktopMapping {
                display: Some("laptop".into()),
                slot: Some(2),
            }),
        )
        .unwrap();
    let ws_ginger = state
        .create_workspace("ginger", Some(studio_id), None, None)
        .unwrap();

    let win_shell = state.create_window(Some(ws_shell)).unwrap();
    let win_plain = state.create_window(None).unwrap();
    let priv_win = state.create_private_window().unwrap();

    // Open ordered ordinary tabs in win_shell (including one with active loan + active grant!).
    let t_pr = state
        .open_tab(
            win_shell,
            "https://github.com/omacom/omasium/pull/482",
            OpenTabOptions {
                title: Some("PR #482".into()),
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let t_docs = state
        .open_tab(
            win_shell,
            "https://docs.rs/gpui",
            OpenTabOptions {
                activate: false,
                title: Some("gpui docs".into()),
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let t_studio_tab = state
        .open_tab(
            win_shell,
            "https://linear.app/ginger",
            OpenTabOptions {
                profile_override: Some(studio_id),
                activate: false,
                title: Some("Linear".into()),
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let t_plain = state
        .open_tab(
            win_plain,
            "https://omasium.dev/",
            OpenTabOptions {
                title: Some("Omasium".into()),
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();

    // Open Private tabs that MUST NEVER be persisted.
    let _priv_t1 = state
        .open_tab(
            priv_win,
            "https://secret.private.invalid/vault",
            OpenTabOptions {
                title: Some("Secret Vault".into()),
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    let _priv_t2 = state
        .open_tab(
            priv_win,
            "https://secret.private.invalid/2fa",
            OpenTabOptions {
                activate: false,
                title: Some("2FA Step".into()),
                ..OpenTabOptions::default()
            },
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    // Attach active loan and active grant onto `t_pr` -> MUST NOT persist into restore records!
    state
        .add_tab_loan(t_pr, "loan_secret_region", Some(&mut engine))
        .unwrap();
    state
        .add_tab_grant(t_pr, "grant_temp_session", Some(&mut engine))
        .unwrap();

    // Create a top-level pin (drifted away from home_url), a 2-level cold folder in `ws_shell`,
    // a cold folder in orphan `ws_ginger` (no open window!), and profile-bound Global Pins.
    let pin_pr = state.pin_tab(t_pr, None).unwrap();
    state
        .set_pin_home(pin_pr, "https://github.com/pulls/review-requested")
        .unwrap();

    let _cold_folder = state
        .restore_cold_folder(
            OrgScope::Workspace(ws_shell),
            &ColdFolderRestoreSpec {
                title: "Infra".into(),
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
                    collapsed: false,
                    pins: vec![ColdPinSpec {
                        title: "Loki".into(),
                        home_url: "https://loki.internal/".into(),
                        current_url: None,
                        profile_id: main_id,
                    }],
                    child_folders: Vec::new(),
                }],
            },
        )
        .unwrap();

    // Orphan workspace folder (ws_ginger has no open window yet — still captured cleanly!).
    let _ginger_folder = state
        .create_folder(
            OrgScope::Workspace(ws_ginger),
            None,
            "Client Assets",
            FolderKind::Pinned,
            true,
        )
        .unwrap();

    let _gp_mail = state
        .add_global_pin("Mail", "https://mail.example.com/", Some(main_id))
        .unwrap();
    let _gp_lin = state
        .add_global_pin("Linear", "https://linear.app/ginger", Some(studio_id))
        .unwrap();

    // Bounded 2-pane split in `win_shell`.
    let pair_id = state
        .split_tabs(
            win_shell,
            t_docs,
            t_studio_tab,
            SplitOptions {
                axis: SplitAxis::Vertical,
                ratio: 0.62,
                focused: SplitPane::Primary,
            },
            &mut engine,
        )
        .unwrap();
    state.set_split_pinned(pair_id, true).unwrap();
    state.focus_window(win_shell, &mut engine).unwrap();
    state.process_engine_events(&mut engine).unwrap();

    // Save snapshot and drop handle (without checkpoint) to verify WAL persistence on reopen.
    {
        let mut store = Store::open(&db_path, "mbp").unwrap();
        let summary = store.save_session_snapshot(&state).unwrap();
        assert_eq!(summary.profiles_saved, 2);
        assert_eq!(summary.workspaces_saved, 2);
        assert_eq!(summary.windows_saved, 2);
        assert_eq!(summary.tabs_saved, 4);
        assert_eq!(summary.folders_saved, 3); // Infra, Logs, Client Assets
        assert_eq!(summary.pins_saved, 3); // pin_pr, Grafana, Loki
        assert_eq!(summary.global_pins_saved, 2);
        assert_eq!(summary.split_pairs_saved, 1);
        assert_eq!(summary.excluded_private_windows, 1);
        assert_eq!(summary.excluded_private_tabs, 2);
        assert_eq!(summary.excluded_loans_and_grants, 2);
    }

    // Reopen from disk and assert ZERO Private URLs/windows exist anywhere in SQLite.
    let mut reopened = Store::open(&db_path, "mbp").unwrap();
    let private_hits: i64 = reopened
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM tabs WHERE url LIKE '%secret.private.invalid%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(private_hits, 0);

    let snap = reopened.load_session_snapshot().unwrap();
    assert_eq!(snap.windows.len(), 2);
    assert_eq!(snap.tabs.len(), 4);
    assert_eq!(snap.split_pairs.len(), 1);
    assert_eq!(snap.split_pairs[0].axis, SplitAxis::Vertical);
    assert!((snap.split_pairs[0].ratio - 0.62).abs() < 1e-4);
    assert!(snap.split_pairs[0].pinned);

    // 1. Pure T5 Cold restore (`engine = None`): zero live views, exact order, zero loans/grants/private!
    let cold_restored = reopened
        .restore_browser_state(clock.clone(), BrowserConfig::default(), None)
        .unwrap();
    assert_eq!(cold_restored.state.windows().len(), 2);
    assert!(
        cold_restored
            .state
            .windows()
            .iter()
            .all(|w| !w.is_private())
    );
    assert_eq!(cold_restored.state.workspaces().len(), 2);
    assert_eq!(cold_restored.state.workspaces()[0].name, "shell");
    assert_eq!(cold_restored.state.workspaces()[1].name, "ginger");
    assert_eq!(cold_restored.state.global_pins().len(), 2);
    assert_eq!(cold_restored.state.global_pins()[0].title, "Mail");
    assert_eq!(cold_restored.state.global_pins()[1].title, "Linear");
    assert_eq!(cold_restored.split_pairs.len(), 1);
    for tab in cold_restored.state.tabs() {
        assert_eq!(tab.tier(), TabLifecycleTier::T5Cold);
        assert!(tab.view_id.is_none());
        assert!(!tab.is_private);
        assert!(tab.lifecycle.active_loans.is_empty());
        assert!(tab.lifecycle.active_grants.is_empty());
    }
    let restored_win_shell = cold_restored.window_id_map[&win_shell];
    let restored_urls: Vec<String> = cold_restored
        .state
        .window(restored_win_shell)
        .unwrap()
        .tabs
        .iter()
        .map(|tid| cold_restored.state.tab(*tid).unwrap().current_url.clone())
        .collect();
    assert_eq!(
        restored_urls,
        vec![
            "https://github.com/omacom/omasium/pull/482",
            "https://docs.rs/gpui",
            "https://linear.app/ginger",
        ]
    );
    // Verify drifted home_url vs current_url preserved on top-level pin AND cold folder pin!
    let restored_pin_pr = cold_restored.pin_id_map[&pin_pr];
    assert_eq!(
        cold_restored.state.pin(restored_pin_pr).unwrap().home_url,
        "https://github.com/pulls/review-requested"
    );
    assert_eq!(
        cold_restored
            .state
            .pin(restored_pin_pr)
            .unwrap()
            .current_url,
        "https://github.com/omacom/omasium/pull/482"
    );

    // Verify workspace ProjectLink & DesktopMapping + drifted cold folder pin + depth-2 child + orphan workspace folder!
    let restored_ws_shell = &cold_restored.state.workspaces()[0];
    assert_eq!(
        restored_ws_shell
            .project_link
            .as_ref()
            .and_then(|l| l.git_repo.as_deref()),
        Some("~/Projects/shell")
    );
    assert_eq!(
        restored_ws_shell
            .desktop_mapping
            .as_ref()
            .and_then(|d| d.slot),
        Some(2)
    );
    // Verify `Infra` (collapsed) -> `Grafana` (drifted current_url) & `Logs` (depth 2).
    let infra_folder = cold_restored
        .folder_id_map
        .values()
        .filter_map(|fid| cold_restored.state.folder(*fid))
        .find(|f| f.title == "Infra")
        .expect("Infra folder restored");
    assert!(infra_folder.collapsed);
    assert_eq!(infra_folder.child_folders.len(), 1);
    let grafana_pin = cold_restored.state.pin(infra_folder.pins[0]).unwrap();
    assert_eq!(grafana_pin.home_url, "https://grafana.internal/");
    assert_eq!(grafana_pin.current_url, "https://grafana.internal/d/cpu");
    assert!(
        cold_restored
            .folder_id_map
            .values()
            .filter_map(|fid| cold_restored.state.folder(*fid))
            .any(|f| f.title == "Client Assets")
    );

    // 2. Live restore (`engine = Some(&mut engine2)`): materializes split pair + focus!
    let mut engine2 = FakeEngine::new();
    let live_restored = reopened
        .restore_browser_state(clock, BrowserConfig::default(), Some(&mut engine2))
        .unwrap();
    assert_eq!(live_restored.split_pairs.len(), 1);
    let mat_pair = live_restored.split_pairs[0]
        .restored_pair_id
        .expect("split materialized");
    let pair = live_restored.state.split_pair(mat_pair).unwrap();
    assert_eq!(pair.axis, SplitAxis::Vertical);
    assert!(pair.pinned);
    assert!((pair.ratio - 0.62).abs() < 1e-4);

    // 3. Closing a tab and saving again soft-deletes (tombstones) the removed row!
    state.close_tab(t_plain, &mut engine).unwrap();
    reopened.save_session_snapshot(&state).unwrap();
    assert_eq!(reopened.count_tombstones("tabs").unwrap(), 1);
    assert_eq!(reopened.load_session_snapshot().unwrap().tabs.len(), 3);
}

#[test]
fn domain_records_fts5_search_and_soft_delete_tombstones() {
    let mut store = Store::open_in_memory("mbp").unwrap();
    let mut ulids = UlidGenerator::with_seed(42);
    let clock = Arc::new(FakeClock::default());
    let state = BrowserState::with_clock(clock);
    let main_profile = state.default_profile_id();
    store.save_session_snapshot(&state).unwrap();

    // Bookmark + soft-delete tombstone.
    let bm_id = ulids.generate(1_797_465_600_000);
    let hlc = store.next_hlc(1_797_465_600_000);
    store
        .upsert_bookmark(&BookmarkRecord {
            id: bm_id,
            profile_id: main_profile,
            url: "https://wayland.freedesktop.org/".into(),
            canonical_url: "https://wayland.freedesktop.org/".into(),
            title: "Wayland Protocol".into(),
            path_tags: "dev/wayland".into(),
            sort_key: "00000000".into(),
            created_at_ms: 1_797_465_600_000,
            hlc_ts: hlc,
            deleted_at: None,
        })
        .unwrap();
    assert_eq!(store.list_bookmarks().unwrap().len(), 1);
    assert!(
        store
            .soft_delete_bookmark(bm_id, 1_797_465_601_000)
            .unwrap()
    );
    assert_eq!(store.list_bookmarks().unwrap().len(), 0);
    assert_eq!(store.count_tombstones("bookmarks").unwrap(), 1);

    // Visited history + FTS5 + forget removes from FTS5 while keeping tombstone.
    let visit_id = ulids.generate(1_797_465_602_000);
    let hlc = store.next_hlc(1_797_465_602_000);
    store
        .upsert_visited_history(&VisitedHistoryRecord {
            id: visit_id,
            profile_id: main_profile,
            workspace_id: None,
            url: "https://omasium.dev/dmabuf".into(),
            host: "omasium.dev".into(),
            title: "Zero-Copy DMA-BUF Composition".into(),
            excerpt: "Importing single-plane Vulkan textures on Asahi".into(),
            visited_at_ms: 1_797_465_602_000,
            hlc_ts: hlc,
            deleted_at: None,
        })
        .unwrap();
    let v_hits = store
        .search_visited("Vulkan", Some(main_profile), 10)
        .unwrap();
    assert_eq!(v_hits.len(), 1);
    assert_eq!(v_hits[0].id, visit_id);
    let cutoff = 1_797_465_602_000 + 86_400_000;
    assert_eq!(store.expire_history(cutoff, 0, 100).unwrap(), 0);
    assert_eq!(store.expire_history(cutoff, 1, 100).unwrap(), 0);
    assert_eq!(store.expire_history(cutoff + 1, 1, 0).unwrap(), 0);
    assert_eq!(store.expire_history(cutoff + 1, 1, 1).unwrap(), 1);
    assert!(store.search_visited("Vulkan", None, 10).unwrap().is_empty());
    assert_eq!(store.expire_history(cutoff + 2, 1, 1).unwrap(), 0);
    store
        .soft_delete_visited(visit_id, 1_797_465_603_000)
        .unwrap();
    assert!(store.search_visited("Vulkan", None, 10).unwrap().is_empty());
    assert_eq!(store.count_tombstones("visited_history").unwrap(), 1);

    // Reading list + FTS5.
    let rl_id = ulids.generate(1_797_465_604_000);
    let hlc = store.next_hlc(1_797_465_604_000);
    store
        .upsert_reading_item(
            &ReadingItemRecord {
                id: rl_id,
                url: "https://lwn.net/Articles/psi".into(),
                canonical_url: "https://lwn.net/Articles/psi".into(),
                title: "Linux Pressure Stall Information".into(),
                site: "lwn.net".into(),
                author: Some("Jonathan Corbet".into()),
                file_path: "2026-12-17-psi.md".into(),
                content_sha256: "deadbeef".into(),
                status: ReadingStatus::Unread,
                scroll_pct: 0.0,
                word_count: 1400,
                tags: vec!["linux".into(), "memory".into()],
                saved_at_ms: 1_797_465_604_000,
                hlc_ts: hlc,
                deleted_at: None,
            },
            "PSI tracks memory reclaim latency across cgroup v2 hierarchies.",
        )
        .unwrap();
    assert_eq!(store.list_reading_items().unwrap().len(), 1);
    let rl_hits = store.search_reading_list("cgroup", 10).unwrap();
    assert_eq!(rl_hits.len(), 1);
    assert_eq!(rl_hits[0].id, rl_id);
    store
        .soft_delete_reading_item(rl_id, 1_797_465_605_000)
        .unwrap();
    assert!(store.list_reading_items().unwrap().is_empty());
    assert!(store.search_reading_list("cgroup", 10).unwrap().is_empty());
    assert_eq!(store.count_tombstones("reading_list").unwrap(), 1);

    // Owner-only Notes metadata + FTS5.
    let note_id = ulids.generate(1_797_465_606_000);
    let hlc = store.next_hlc(1_797_465_606_000);
    store
        .upsert_note_meta(
            &NoteMetaRecord {
                id: note_id,
                scope_kind: NoteScopeKind::Page,
                canonical_url: Some("https://github.com/omacom/omasium/pull/482".into()),
                pin_id: None,
                workspace_id: None,
                file_path: "pr-482.md".into(),
                title: "PR 482 review scratchpad".into(),
                content_sha256: "cafebabe".into(),
                updated_at_ms: 1_797_465_606_000,
                hlc_ts: hlc,
                deleted_at: None,
            },
            "- verify EDID serial fallback during Hyprland hotplug",
        )
        .unwrap();
    assert_eq!(store.list_notes_meta().unwrap().len(), 1);
    let n_hits = store.search_notes("EDID", 10).unwrap();
    assert_eq!(n_hits.len(), 1);
    assert_eq!(n_hits[0].id, note_id);
    store
        .soft_delete_note_meta(note_id, 1_797_465_607_000)
        .unwrap();
    assert!(store.list_notes_meta().unwrap().is_empty());
    assert!(store.search_notes("EDID", 10).unwrap().is_empty());
    assert_eq!(store.count_tombstones("notes_meta").unwrap(), 1);

    // Shield overrides + Downloads + tombstones.
    let sh_id = ulids.generate(1_797_465_608_000);
    let hlc = store.next_hlc(1_797_465_608_000);
    store
        .upsert_shield_override(&ShieldOverrideRecord {
            id: sh_id,
            host: "bank.example.com".into(),
            mode: ShieldMode::Off,
            allowed_hosts: vec!["cdn.bank.example.com".into()],
            hlc_ts: hlc,
            deleted_at: None,
        })
        .unwrap();
    let loaded_shield = store
        .get_shield_override("bank.example.com")
        .unwrap()
        .unwrap();
    assert_eq!(loaded_shield.mode, ShieldMode::Off);
    assert!(
        store
            .soft_delete_shield_override("bank.example.com", 1_797_465_608_500)
            .unwrap()
    );
    assert!(
        store
            .get_shield_override("bank.example.com")
            .unwrap()
            .is_none()
    );
    assert_eq!(store.count_tombstones("shield_overrides").unwrap(), 1);

    let dl_id = ulids.generate(1_797_465_609_000);
    let hlc = store.next_hlc(1_797_465_609_000);
    store
        .upsert_download(&DownloadRecord {
            id: dl_id,
            profile_id: main_profile,
            url: "https://omasium.dev/trace.json".into(),
            target_path: "/home/user/Downloads/trace.json".into(),
            filename: "trace.json".into(),
            mime_type: Some("application/json".into()),
            total_bytes: Some(4096),
            received_bytes: 4096,
            state: DownloadState::Completed,
            started_at_ms: 1_797_465_609_000,
            completed_at_ms: Some(1_797_465_609_500),
            hlc_ts: hlc,
            deleted_at: None,
        })
        .unwrap();
    assert_eq!(store.list_downloads().unwrap().len(), 1);
    assert!(
        store
            .soft_delete_download(dl_id, 1_797_465_609_900)
            .unwrap()
    );
    assert!(store.list_downloads().unwrap().is_empty());
    assert_eq!(store.count_tombstones("downloads").unwrap(), 1);
}

#[test]
fn transactional_migration_rollback_and_interrupted_write_recovery() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("recovery.sqlite");

    // 1. Seed valid v1 state.
    let clock = Arc::new(FakeClock::default());
    let mut state = BrowserState::with_clock(clock);
    let mut engine = FakeEngine::new();
    let win = state.create_window(None).unwrap();
    state
        .open_tab(
            win,
            "https://omasium.dev/important",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    state.process_engine_events(&mut engine).unwrap();

    let mut store = Store::open(&db_path, "mbp").unwrap();
    store.save_session_snapshot(&state).unwrap();

    // 2. Interrupted / failing v4 migration must roll back atomically!
    let faulty_v4 = [Migration {
        version: 4,
        name: "interrupted_migration",
        sql: "CREATE TABLE partial_should_rollback (id TEXT PRIMARY KEY);
              THIS IS INVALID SQL SIMULATING MID-MIGRATION FAILURE;",
    }];
    let err = store
        .apply_migrations(&faulty_v4, 1_797_465_610_000)
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::MigrationFailed { version: 4, .. }
    ));

    // Partial table must NOT exist, schema_migrations stays at v3, existing rows preserved!
    let partial_exists: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'partial_should_rollback'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(partial_exists, 0);
    assert_eq!(store.applied_migrations().unwrap().len(), 3);
    assert_eq!(store.load_session_snapshot().unwrap().tabs.len(), 1);

    // Subsequent valid v4 migration succeeds cleanly.
    let valid_v4 = [Migration {
        version: 4,
        name: "add_device_metadata",
        sql: "CREATE TABLE device_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    }];
    let applied = store
        .apply_migrations(&valid_v4, 1_797_465_611_000)
        .unwrap();
    assert_eq!(applied.len(), 4);

    // 3. Interrupted write transaction (dropped without commit) preserves previous data cleanly!
    {
        let tx = store
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute("UPDATE tabs SET title = 'CORRUPT_UNCOMMITTED'", [])
            .unwrap();
        // Drop `tx` without calling `commit()` -> automatic SQLite ROLLBACK!
    }
    drop(store);

    // Reopen from disk and confirm clean recovery + intact data + integrity check.
    let recovered = Store::open(&db_path, "mbp").unwrap();
    recovered.check_integrity().unwrap();
    let snap = recovered.load_session_snapshot().unwrap();
    assert_eq!(snap.tabs.len(), 1);
    assert_ne!(snap.tabs[0].title, "CORRUPT_UNCOMMITTED");
    assert_eq!(snap.tabs[0].url, "https://omasium.dev/important");
}

#[test]
fn site_permissions_and_zoom_levels_persist_per_profile() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("perms.sqlite");
    let mut store = Store::open(&db_path, "mbp").unwrap();

    store
        .set_site_permission(
            "main",
            "https://meet.example.com",
            "camera",
            SitePermissionDecision::Allow,
            1000,
        )
        .unwrap();
    store
        .set_site_permission(
            "main",
            "https://meet.example.com",
            "notifications",
            SitePermissionDecision::Deny,
            1001,
        )
        .unwrap();
    store
        .set_site_permission(
            "studio",
            "https://meet.example.com",
            "camera",
            SitePermissionDecision::Deny,
            1002,
        )
        .unwrap();

    assert_eq!(
        store
            .get_site_permission("main", "https://meet.example.com", "camera")
            .unwrap(),
        Some(SitePermissionDecision::Allow)
    );
    assert_eq!(
        store
            .get_site_permission("studio", "https://meet.example.com", "camera")
            .unwrap(),
        Some(SitePermissionDecision::Deny)
    );
    assert_eq!(
        store
            .list_site_permissions("main", Some("https://meet.example.com"))
            .unwrap()
            .len(),
        2
    );

    store
        .delete_site_permission("main", "https://meet.example.com", "notifications")
        .unwrap();
    assert_eq!(
        store
            .get_site_permission("main", "https://meet.example.com", "notifications")
            .unwrap(),
        None
    );

    store
        .set_site_zoom("main", "Example.COM", 1.5, 2000)
        .unwrap();
    assert_eq!(
        store.get_site_zoom("main", "example.com").unwrap(),
        Some(1.5)
    );
    assert_eq!(store.get_site_zoom("studio", "example.com").unwrap(), None);
    store
        .set_site_zoom("main", "example.com", 0.0, 2001)
        .unwrap();
    assert_eq!(store.get_site_zoom("main", "example.com").unwrap(), None);
}

#[test]
fn undo_import_restores_updates_and_rolls_back_the_whole_batch_on_conflict() {
    let mut store = Store::open_in_memory("mbp").unwrap();
    let mut ids = UlidGenerator::with_seed(42);
    let state = BrowserState::with_clock(Arc::new(FakeClock::default()));
    store.save_session_snapshot(&state).unwrap();
    let old = BookmarkRecord {
        id: ids.generate(1000),
        profile_id: state.default_profile_id(),
        url: "https://one.test/".into(),
        canonical_url: "https://one.test/".into(),
        title: "Existing".into(),
        path_tags: "work".into(),
        sort_key: "1".into(),
        created_at_ms: 1000,
        hlc_ts: store.next_hlc(1000),
        deleted_at: None,
    };
    store.upsert_bookmark(&old).unwrap();
    let updated = BookmarkRecord {
        title: "Imported".into(),
        hlc_ts: store.next_hlc(1010),
        ..old.clone()
    };
    let added = BookmarkRecord {
        id: ids.generate(1011),
        url: "https://two.test/".into(),
        canonical_url: "https://two.test/".into(),
        sort_key: "2".into(),
        hlc_ts: store.next_hlc(1011),
        ..updated.clone()
    };
    store
        .upsert_bookmark_batch(&[added.clone(), updated.clone()])
        .unwrap();
    let mut changes = vec![(added, None), (updated.clone(), Some(old.clone()))];
    changes[1].0.hlc_ts = old.hlc_ts.clone();
    assert!(store.undo_bookmark_batch(&changes, 1020).is_err());
    assert_eq!(store.list_bookmarks().unwrap().len(), 2);
    assert_eq!(store.count_tombstones("bookmarks").unwrap(), 0);
    changes[1].0 = updated;
    store.undo_bookmark_batch(&changes, 1030).unwrap();
    let current = store.list_bookmarks().unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].id, old.id);
    assert_eq!(current[0].title, old.title);
    assert_ne!(current[0].hlc_ts, old.hlc_ts);
    assert_eq!(store.count_tombstones("bookmarks").unwrap(), 1);
}

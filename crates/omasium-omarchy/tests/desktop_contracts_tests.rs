use omasium_config::{MediaConfig, MprisPrivateMode};
use omasium_core::{BrowserState, OpenTabOptions, TabId, UlidGenerator, WindowId, WorkspaceId};
use omasium_engine::FakeEngine;
use omasium_omarchy::{
    BarChipState, BarChipStateMachine, DesktopNotification, GlobalKeyBinding, LauncherIndexBuilder,
    LauncherIndexConfig, LauncherTabInput, MPRIS_BUS_NAME, MPRIS_OBJECT_PATH, MediaPlaybackStatus,
    MediaTabState, MprisCommand, MprisController, NotificationCenter, NotificationKind,
    NotificationUrgency, PRIVATE_PLAYBACK_TITLE, PRIVATE_TRACK_OBJECT_PATH, SessionActivityState,
    SupervisedSessionEntry, SupervisionRole, WaitingReason, clean_safe_origin,
    export_which_key_shortcuts,
};
use std::collections::{BTreeMap, BTreeSet};

fn next_win(ids: &mut UlidGenerator) -> WindowId {
    WindowId::from_ulid(ids.generate(1_700_000_000_000))
}

fn next_tab(ids: &mut UlidGenerator) -> TabId {
    TabId::from_ulid(ids.generate(1_700_000_000_000))
}

fn next_ws(ids: &mut UlidGenerator) -> WorkspaceId {
    WorkspaceId::from_ulid(ids.generate(1_700_000_000_000))
}

// ---------------------------------------------------------------------------
// Launcher Index Tests (`BWB-1541`)
// ---------------------------------------------------------------------------

#[test]
fn launcher_index_is_opt_in_and_strictly_excludes_private_loans_and_query_strings() {
    let mut ids = UlidGenerator::with_seed(42);
    let win_normal = next_win(&mut ids);
    let win_private = next_win(&mut ids);
    let ws_shell = next_ws(&mut ids);

    let tab_normal = next_tab(&mut ids);
    let tab_url_title = next_tab(&mut ids);
    let tab_private_flag = next_tab(&mut ids);
    let tab_private_win = next_tab(&mut ids);
    let tab_loan = next_tab(&mut ids);
    let tab_agent = next_tab(&mut ids);
    let tab_handoff = next_tab(&mut ids);
    let tab_oauth = next_tab(&mut ids);
    let tab_data = next_tab(&mut ids);

    let inputs = vec![
        LauncherTabInput {
            tab_id: tab_normal,
            window_id: win_normal,
            title: "PR #482 · Fix hotplug".to_owned(),
            url: "https://user:secret@github.com/omarchy/shell/pull/482?token=secret123&utm_source=x#diff"
                .to_owned(),
            profile_name: "Main".to_owned(),
            workspace_id: Some(ws_shell),
            workspace_name: Some("shell".to_owned()),
            is_private: false,
            is_private_window: false,
            has_active_loan: false,
            is_agent_tab: false,
            in_private_handoff: false,
            is_pinned: true,
        },
        LauncherTabInput {
            tab_id: tab_url_title,
            window_id: win_normal,
            title: "https://docs.example.com/internal?api_key=leaked_secret_999".to_owned(),
            url: "https://docs.example.com/internal?api_key=leaked_secret_999".to_owned(),
            profile_name: "Main".to_owned(),
            workspace_id: None,
            workspace_name: None,
            is_private: false,
            is_private_window: false,
            has_active_loan: false,
            is_agent_tab: false,
            in_private_handoff: false,
            is_pinned: false,
        },
        LauncherTabInput {
            tab_id: tab_private_flag,
            window_id: win_normal,
            title: "Secret Private Tab".to_owned(),
            url: "https://private.example.com/page".to_owned(),
            profile_name: "Main".to_owned(),
            workspace_id: None,
            workspace_name: None,
            is_private: true,
            is_private_window: false,
            has_active_loan: false,
            is_agent_tab: false,
            in_private_handoff: false,
            is_pinned: false,
        },
        LauncherTabInput {
            tab_id: tab_private_win,
            window_id: win_private,
            title: "Private Window Banking".to_owned(),
            url: "https://bank.example.com/account".to_owned(),
            profile_name: "Private".to_owned(),
            workspace_id: None,
            workspace_name: None,
            is_private: false,
            is_private_window: true,
            has_active_loan: false,
            is_agent_tab: false,
            in_private_handoff: false,
            is_pinned: false,
        },
        LauncherTabInput {
            tab_id: tab_loan,
            window_id: win_normal,
            title: "Loaned Draft Spec".to_owned(),
            url: "https://notes.example.com/loan".to_owned(),
            profile_name: "Main".to_owned(),
            workspace_id: None,
            workspace_name: None,
            is_private: false,
            is_private_window: false,
            has_active_loan: true,
            is_agent_tab: false,
            in_private_handoff: false,
            is_pinned: false,
        },
        LauncherTabInput {
            tab_id: tab_agent,
            window_id: win_normal,
            title: "Agent Controlled".to_owned(),
            url: "https://doc.qt.io/qt-6/".to_owned(),
            profile_name: "Main".to_owned(),
            workspace_id: None,
            workspace_name: None,
            is_private: false,
            is_private_window: false,
            has_active_loan: false,
            is_agent_tab: true,
            in_private_handoff: false,
            is_pinned: false,
        },
        LauncherTabInput {
            tab_id: tab_handoff,
            window_id: win_normal,
            title: "2FA Verification".to_owned(),
            url: "https://stage.shell.dev/verify".to_owned(),
            profile_name: "Main".to_owned(),
            workspace_id: None,
            workspace_name: None,
            is_private: false,
            is_private_window: false,
            has_active_loan: false,
            is_agent_tab: false,
            in_private_handoff: true,
            is_pinned: false,
        },
        LauncherTabInput {
            tab_id: tab_oauth,
            window_id: win_normal,
            title: "OAuth Callback".to_owned(),
            url: "http://127.0.0.1:8787/oauth/callback?code=auth_secret".to_owned(),
            profile_name: "Main".to_owned(),
            workspace_id: None,
            workspace_name: None,
            is_private: false,
            is_private_window: false,
            has_active_loan: false,
            is_agent_tab: false,
            in_private_handoff: false,
            is_pinned: false,
        },
        LauncherTabInput {
            tab_id: tab_data,
            window_id: win_normal,
            title: "Inline Data".to_owned(),
            url: "data:text/html,<h1>secret</h1>".to_owned(),
            profile_name: "Main".to_owned(),
            workspace_id: None,
            workspace_name: None,
            is_private: false,
            is_private_window: false,
            has_active_loan: false,
            is_agent_tab: false,
            in_private_handoff: false,
            is_pinned: false,
        },
    ];

    // Disabled by default (strictly opt-in).
    let disabled =
        LauncherIndexBuilder::new(LauncherIndexConfig::default()).build_from_inputs(&inputs);
    assert!(!disabled.enabled);
    assert!(disabled.entries.is_empty());

    // Opted in: exports ONLY the two eligible human tabs with cleaned origins & titles.
    let snapshot = LauncherIndexBuilder::enabled().build_from_inputs(&inputs);
    assert!(snapshot.enabled);
    assert_eq!(snapshot.entries.len(), 2);

    let first = &snapshot.entries[0];
    assert_eq!(first.tab_id, tab_normal);
    assert_eq!(first.title, "PR #482 · Fix hotplug");
    assert_eq!(first.origin, "https://github.com");
    assert_eq!(first.workspace_name.as_deref(), Some("shell"));
    assert!(first.is_pinned);
    assert_eq!(
        snapshot.find_by_focus_id(&first.focus_id).unwrap().tab_id,
        tab_normal
    );

    let second = &snapshot.entries[1];
    assert_eq!(second.tab_id, tab_url_title);
    assert_eq!(second.origin, "https://docs.example.com");
    assert_eq!(second.title, "https://docs.example.com");

    // Verify zero sensitive leakage in serialized JSON output.
    let json = snapshot.to_json().unwrap();
    for forbidden in [
        "secret123",
        "leaked_secret_999",
        "user:secret",
        "Private Window Banking",
        "Secret Private Tab",
        "Loaned Draft Spec",
        "Agent Controlled",
        "2FA Verification",
        "auth_secret",
    ] {
        assert!(
            !json.contains(forbidden),
            "launcher JSON leaked `{forbidden}`: {json}"
        );
    }

    // Explicit safe origin checks.
    assert_eq!(
        clean_safe_origin("http://localhost:3000/admin?k=v#frag").as_deref(),
        Some("http://localhost:3000")
    );
    assert_eq!(clean_safe_origin("javascript:alert(1)"), None);
    assert_eq!(clean_safe_origin("file:///etc/passwd"), None);
}

#[test]
fn launcher_index_integrates_directly_with_browser_state() {
    let mut engine = FakeEngine::new();
    let mut state = BrowserState::new();

    let normal_win = state.create_window(None).unwrap();
    let normal_tab = state
        .open_tab(
            normal_win,
            "https://docs.rs/zbus/5.19.0?token=xyz",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let private_win = state.create_private_window().unwrap();
    let _private_tab = state
        .open_tab(
            private_win,
            "https://private.bank.test/dashboard",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    let loaned_tab = state
        .open_tab(
            normal_win,
            "https://github.com/org/repo?secret=1",
            OpenTabOptions::default(),
            &mut engine,
        )
        .unwrap();
    state
        .add_tab_loan(loaned_tab, "loan-1", Some(&mut engine))
        .unwrap();

    let snapshot = LauncherIndexBuilder::enabled().build_from_browser_state(&state);
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(snapshot.entries[0].tab_id, normal_tab);
    assert_eq!(snapshot.entries[0].origin, "https://docs.rs");
}

// ---------------------------------------------------------------------------
// Which Key / Shortcut Export Tests (`BWB-1542`)
// ---------------------------------------------------------------------------

#[test]
fn which_key_export_includes_peek_defaults_and_never_claims_super_digits() {
    let mut globals = BTreeMap::new();
    // Attempt to hijack Super+1 and Super+9 even with override_omarchy = true!
    globals.insert(
        "Super+1".to_owned(),
        GlobalKeyBinding {
            label: "Workspace hijack".to_owned(),
            action: "tab.open".to_owned(),
            args: BTreeMap::new(),
            override_omarchy: true,
        },
    );
    globals.insert(
        "Super+9".to_owned(),
        GlobalKeyBinding {
            label: "Digit 9 hijack".to_owned(),
            action: "tab.open".to_owned(),
            args: BTreeMap::new(),
            override_omarchy: true,
        },
    );
    // Protected Omarchy shortcut without override_omarchy -> skipped.
    globals.insert(
        "Super+Shift+B".to_owned(),
        GlobalKeyBinding {
            label: "Default browser collision".to_owned(),
            action: "window.new".to_owned(),
            args: BTreeMap::new(),
            override_omarchy: false,
        },
    );
    // Valid user command shortcut -> exported.
    globals.insert(
        "Super+Alt+R".to_owned(),
        GlobalKeyBinding {
            label: "Open review queue".to_owned(),
            action: "user.review_queue".to_owned(),
            args: BTreeMap::new(),
            override_omarchy: false,
        },
    );
    // Unknown action -> skipped.
    globals.insert(
        "Super+Alt+Z".to_owned(),
        GlobalKeyBinding {
            label: "Bogus action".to_owned(),
            action: "totally.nonexistent".to_owned(),
            args: BTreeMap::new(),
            override_omarchy: false,
        },
    );

    let mut user_cmds = BTreeSet::new();
    user_cmds.insert("review_queue".to_owned());

    let exported = export_which_key_shortcuts(&globals, &user_cmds, true);

    // Defaults present.
    let peek = exported
        .find_by_chord("Super+Alt+B")
        .expect("Super+Alt+B default");
    assert_eq!(peek.command, "omasium --peek");
    assert_eq!(peek.hyprland_chord, "SUPER + ALT + B");
    assert!(peek.is_default);

    let peek_clip = exported
        .find_by_chord("Super+Ctrl+B")
        .expect("Super+Ctrl+B default");
    assert_eq!(peek_clip.command, "omasium --peek --clipboard");
    assert_eq!(peek_clip.hyprland_chord, "SUPER + CTRL + B");

    // Valid custom command exported.
    let custom = exported
        .find_by_chord("Super+Alt+R")
        .expect("user.review_queue");
    assert_eq!(custom.command, "omasium call user.review_queue");
    assert!(!custom.is_default);

    // Super+digits and invalid/colliding chords NEVER exported.
    assert!(exported.find_by_chord("Super+1").is_none());
    assert!(exported.find_by_chord("Super+9").is_none());
    assert!(exported.find_by_chord("Super+Shift+B").is_none());
    assert!(exported.find_by_chord("Super+Alt+Z").is_none());
    assert_eq!(exported.skipped.len(), 4);

    let lua = exported.render_omarchy_lua();
    assert!(lua.contains("o.bind(\"SUPER + ALT + B\", \"Little Omasium\", \"omasium --peek\")"));
    assert!(lua.contains("o.bind(\"SUPER + CTRL + B\", \"Little Omasium (clipboard)\", \"omasium --peek --clipboard\")"));
    assert!(!lua.contains("SUPER + 1"));
    assert!(!lua.contains("SUPER + 9"));
}

// ---------------------------------------------------------------------------
// Bar Chip & Notifications Tests (`BWB-1543`)
// ---------------------------------------------------------------------------

#[test]
fn bar_chip_hidden_when_idle_tracks_roles_and_masks_details_when_locked() {
    let mut ids = UlidGenerator::with_seed(99);
    let mut machine = BarChipStateMachine::new();

    // Ordinary browsing: completely hidden.
    assert_eq!(machine.state(), BarChipState::Hidden);

    machine.upsert_session(SupervisedSessionEntry {
        session_id: "s-work".to_owned(),
        client_label: "Codex · T3".to_owned(),
        machine: "local".to_owned(),
        workspace_name: Some("shell".to_owned()),
        origin: "doc.qt.io".to_owned(),
        tab_id: Some(next_tab(&mut ids)),
        window_id: Some(next_win(&mut ids)),
        state: SessionActivityState::Working {
            summary: "Reading screenAdded".to_owned(),
        },
    });
    machine.upsert_session(SupervisedSessionEntry {
        session_id: "s-wait".to_owned(),
        client_label: "Claude · T3".to_owned(),
        machine: "rz".to_owned(),
        workspace_name: Some("shell".to_owned()),
        origin: "stage.shell.dev".to_owned(),
        tab_id: Some(next_tab(&mut ids)),
        window_id: Some(next_win(&mut ids)),
        state: SessionActivityState::Waiting {
            reason: WaitingReason::TwoFactor,
            summary: "2FA required".to_owned(),
            decision_id: Some("dec-42".to_owned()),
        },
    });
    machine.upsert_session(SupervisedSessionEntry {
        session_id: "s-prob".to_owned(),
        client_label: "Grok · Terminal".to_owned(),
        machine: "pi".to_owned(),
        workspace_name: Some("shell".to_owned()),
        origin: "ci.shell.dev".to_owned(),
        tab_id: None,
        window_id: None,
        state: SessionActivityState::Problem {
            summary: "CLI disconnected".to_owned(),
        },
    });
    machine.upsert_session(SupervisedSessionEntry {
        session_id: "s-you".to_owned(),
        client_label: "Codex · T3".to_owned(),
        machine: "local".to_owned(),
        workspace_name: Some("ginger".to_owned()),
        origin: "preview.ginger.dev".to_owned(),
        tab_id: Some(next_tab(&mut ids)),
        window_id: Some(next_win(&mut ids)),
        state: SessionActivityState::HumanTakeover {
            summary: "Human editing form".to_owned(),
        },
    });

    // Unlocked snapshot exposes counts, glyphs, text, and ordered flyout items.
    let unlocked = machine.state();
    let snap = unlocked.snapshot().expect("visible chip");
    assert!(!snap.locked);
    assert_eq!(snap.counts.working, 1);
    assert_eq!(snap.counts.waiting, 1); // HumanTakeover excluded from waiting!
    assert_eq!(snap.counts.problem, 1);
    assert_eq!(snap.counts.human_takeover, 1);
    assert_eq!(snap.segments.len(), 4);
    assert_eq!(snap.segments[0].glyph, "▸");
    assert_eq!(snap.segments[1].glyph, "⏸");
    assert_eq!(snap.segments[2].glyph, "●");
    assert_eq!(snap.segments[3].label, "You");
    assert_eq!(snap.segments[3].role, SupervisionRole::HumanControl);
    assert_eq!(snap.flyout_items.len(), 4);
    // Waiting item sorted first.
    assert_eq!(snap.flyout_items[0].session_id, "s-wait");
    assert_eq!(snap.flyout_items[0].origin, "stage.shell.dev");

    // Lock the desktop session: counts remain, ALL identifying details suppressed!
    machine.set_locked(true);
    let locked_state = machine.state();
    let locked_snap = locked_state.snapshot().expect("visible locked chip");
    assert!(locked_snap.locked);
    assert_eq!(locked_snap.counts.waiting, 1);
    assert!(locked_snap.flyout_items.is_empty());

    let locked_json = serde_json::to_string(&locked_state).unwrap();
    for secret in [
        "stage.shell.dev",
        "preview.ginger.dev",
        "doc.qt.io",
        "ci.shell.dev",
        "Claude",
        "Codex",
        "Grok",
        "2FA required",
        "ginger",
        "shell",
        "dec-42",
    ] {
        assert!(
            !locked_json.contains(secret),
            "locked bar chip leaked `{secret}`: {locked_json}"
        );
    }

    // Disconnecting all sessions returns chip to Hidden even while locked.
    machine.clear_sessions();
    assert_eq!(machine.state(), BarChipState::Hidden);
}

#[test]
fn notification_dismissal_keeps_pending_request_in_chip_and_masks_when_locked() {
    let mut center = NotificationCenter::new();
    center.post(DesktopNotification {
        id: "notif-1".to_owned(),
        kind: NotificationKind::PrivateHandoff,
        urgency: NotificationUrgency::Critical,
        title: "Claude · T3 needs 2FA".to_owned(),
        body: "Verify stage.shell.dev".to_owned(),
        origin: Some("stage.shell.dev".to_owned()),
        decision_id: Some("dec-99".to_owned()),
        tab_id: None,
        window_id: None,
        dismissed: false,
        pending_in_chip: true,
    });

    // When locked, visible notification masks site and client details.
    let locked_views = center.visible(true);
    assert_eq!(locked_views.len(), 1);
    assert!(locked_views[0].masked);
    assert_eq!(locked_views[0].origin, None);
    assert!(!locked_views[0].title.contains("Claude"));
    assert!(!locked_views[0].body.contains("stage.shell.dev"));

    // Dismissing desktop toast leaves pending request intact in chip.
    assert!(center.dismiss("notif-1"));
    assert!(center.visible(false).is_empty());
    assert_eq!(center.pending_requests().len(), 1);
    assert_eq!(
        center.pending_requests()[0].decision_id.as_deref(),
        Some("dec-99")
    );

    // Explicit human decision clears pending state.
    assert_eq!(center.resolve_decision("dec-99"), 1);
    assert!(center.pending_requests().is_empty());
}

// ---------------------------------------------------------------------------
// MPRIS2 Controller Tests (`BWB-1688`)
// ---------------------------------------------------------------------------

#[test]
fn mpris_zero_zombie_state_and_transport_controls() {
    assert_eq!(MPRIS_BUS_NAME, "org.mpris.MediaPlayer2.omasium");
    assert_eq!(MPRIS_OBJECT_PATH, "/org/mpris/MediaPlayer2");

    let ctrl = MprisController::default();
    // Initial empty state: Stopped, CanControl = false, empty metadata.
    assert_eq!(ctrl.playback_status(), MediaPlaybackStatus::Stopped);
    assert!(!ctrl.can_control());
    assert!(ctrl.metadata().is_empty());
    assert!(ctrl.handle_play_pause().is_none());

    let mut ids = UlidGenerator::with_seed(7);
    let tab1 = next_tab(&mut ids);
    let mut media1 = MediaTabState::new(
        tab1,
        false,
        MediaPlaybackStatus::Playing,
        "Rust Wayland Deep Dive",
    );
    media1.artist = Some("Omarchy Talks".to_owned());
    media1.album = Some("2026 Live".to_owned());
    media1.url = Some("https://video.example.com/watch?v=42".to_owned());
    media1.artwork_url = Some("https://cdn.example.com/thumb.jpg".to_owned());
    media1.length_us = Some(120_000_000);
    media1.can_go_next = true;
    media1.can_go_previous = false;

    ctrl.update_tab(media1.clone());
    let snap = ctrl.snapshot();
    assert!(snap.has_active_player);
    assert_eq!(snap.playback_status, MediaPlaybackStatus::Playing);
    assert!(snap.can_control);
    assert!(snap.can_go_next);
    assert!(!snap.can_go_previous);
    assert_eq!(
        snap.metadata.title.as_deref(),
        Some("Rust Wayland Deep Dive")
    );
    assert_eq!(snap.metadata.artist, vec!["Omarchy Talks".to_owned()]);

    // Verify D-Bus a{sv} map conversion populates required MPRIS2 keys cleanly.
    let dbus_map = snap.metadata.to_dbus_map();
    assert!(dbus_map.contains_key("mpris:trackid"));
    assert!(dbus_map.contains_key("xesam:title"));
    assert!(dbus_map.contains_key("xesam:artist"));
    assert!(dbus_map.contains_key("xesam:url"));
    assert!(dbus_map.contains_key("mpris:artUrl"));
    assert!(dbus_map.contains_key("mpris:length"));

    // Transport commands target active tab cleanly.
    assert_eq!(
        ctrl.handle_pause(),
        Some(MprisCommand::Pause { tab_id: tab1 })
    );
    assert_eq!(
        ctrl.handle_play(),
        Some(MprisCommand::Play { tab_id: tab1 })
    );
    assert_eq!(
        ctrl.handle_play_pause(),
        Some(MprisCommand::PlayPause { tab_id: tab1 })
    );
    assert_eq!(
        ctrl.handle_next(),
        Some(MprisCommand::Next { tab_id: tab1 })
    );
    assert_eq!(ctrl.handle_previous(), None); // can_go_previous == false

    // Stop via MPRIS immediately removes active player (zero zombie state!).
    assert_eq!(
        ctrl.handle_stop(),
        Some(MprisCommand::Stop { tab_id: tab1 })
    );
    assert_eq!(ctrl.playback_status(), MediaPlaybackStatus::Stopped);
    assert!(!ctrl.can_control());
    assert!(ctrl.metadata().is_empty());
    assert!(ctrl.metadata().to_dbus_map().is_empty());

    // Closing the last media tab also clears state immediately.
    ctrl.update_tab(media1);
    assert!(ctrl.can_control());
    assert!(ctrl.remove_tab(tab1));
    assert_eq!(ctrl.playback_status(), MediaPlaybackStatus::Stopped);
    assert!(!ctrl.can_control());
    assert!(ctrl.metadata().is_empty());

    // Reporting Stopped status on the last media tab also clears state immediately.
    let mut stopped = MediaTabState::new(tab1, false, MediaPlaybackStatus::Playing, "Track");
    ctrl.update_tab(stopped.clone());
    assert!(ctrl.can_control());
    stopped.status = MediaPlaybackStatus::Stopped;
    ctrl.update_tab(stopped);
    assert_eq!(ctrl.playback_status(), MediaPlaybackStatus::Stopped);
    assert!(!ctrl.can_control());
    assert!(ctrl.metadata().is_empty());
}

#[test]
fn mpris_private_window_privacy_hide_and_generic_modes() {
    let mut ids = UlidGenerator::with_seed(8);
    let private_tab = next_tab(&mut ids);
    let normal_tab = next_tab(&mut ids);

    let mut private_media = MediaTabState::new(
        private_tab,
        true,
        MediaPlaybackStatus::Playing,
        "Top Secret Private Video",
    );
    private_media.artist = Some("Secret Channel".to_owned());
    private_media.album = Some("Private Playlist".to_owned());
    private_media.url = Some("https://private.example.com/watch?id=secret".to_owned());
    private_media.artwork_url = Some("https://private.example.com/thumb.png".to_owned());
    private_media.length_us = Some(900_000_000);
    private_media.can_go_next = true;

    // 1. Default mode (`MprisPrivateMode::Hide`): Private tab completely suppressed.
    let ctrl = MprisController::default();
    assert_eq!(ctrl.config().mpris_private, MprisPrivateMode::Hide);
    ctrl.update_tab(private_media.clone());

    let hidden_snap = ctrl.snapshot();
    assert!(!hidden_snap.has_active_player);
    assert_eq!(hidden_snap.playback_status, MediaPlaybackStatus::Stopped);
    assert!(!hidden_snap.can_control);
    assert!(hidden_snap.metadata.is_empty());
    assert!(hidden_snap.metadata.to_dbus_map().is_empty());
    assert!(ctrl.handle_play_pause().is_none());

    // When a normal tab ALSO plays under `Hide`, only the normal tab is exposed.
    ctrl.update_tab(MediaTabState::new(
        normal_tab,
        false,
        MediaPlaybackStatus::Paused,
        "Public Podcast",
    ));
    let mixed = ctrl.snapshot();
    assert_eq!(mixed.active_tab_id, Some(normal_tab));
    assert_eq!(mixed.metadata.title.as_deref(), Some("Public Podcast"));
    ctrl.remove_tab(normal_tab);
    assert_eq!(ctrl.playback_status(), MediaPlaybackStatus::Stopped);

    // 2. Opt-in `MprisPrivateMode::Generic`: transport controls work, zero metadata leakage.
    ctrl.set_config(MediaConfig {
        mpris: true,
        mpris_private: MprisPrivateMode::Generic,
        ..MediaConfig::default()
    });
    let generic = ctrl.snapshot();
    assert!(generic.has_active_player);
    assert!(generic.is_private_generic);
    assert_eq!(generic.playback_status, MediaPlaybackStatus::Playing);
    assert!(generic.can_control);
    assert_eq!(
        generic.metadata.track_id.as_deref(),
        Some(PRIVATE_TRACK_OBJECT_PATH)
    );
    assert_eq!(
        generic.metadata.title.as_deref(),
        Some(PRIVATE_PLAYBACK_TITLE)
    );
    assert!(generic.metadata.artist.is_empty());
    assert_eq!(generic.metadata.album, None);
    assert_eq!(generic.metadata.url, None);
    assert_eq!(generic.metadata.art_url, None);
    assert_eq!(generic.metadata.length_us, None);

    // Verify D-Bus map has strictly trackid + title and zero leaked keys.
    let generic_map = generic.metadata.to_dbus_map();
    assert_eq!(generic_map.len(), 2);
    assert!(generic_map.contains_key("mpris:trackid"));
    assert!(generic_map.contains_key("xesam:title"));
    assert!(!generic_map.contains_key("xesam:url"));
    assert!(!generic_map.contains_key("xesam:artist"));
    assert!(!generic_map.contains_key("xesam:album"));
    assert!(!generic_map.contains_key("mpris:artUrl"));
    assert!(!generic_map.contains_key("mpris:length"));

    // Transport controls still drive the private tab cleanly.
    assert_eq!(
        ctrl.handle_play_pause(),
        Some(MprisCommand::PlayPause {
            tab_id: private_tab
        })
    );

    // Switching back to `Hide` live purges everything immediately.
    ctrl.set_config(MediaConfig {
        mpris: true,
        mpris_private: MprisPrivateMode::Hide,
        ..MediaConfig::default()
    });
    assert_eq!(ctrl.playback_status(), MediaPlaybackStatus::Stopped);
    assert!(!ctrl.can_control());
    assert!(ctrl.metadata().is_empty());
}

#[test]
fn mpris_multi_tab_priority_fallback_channel_and_disable_switch() {
    let mut ids = UlidGenerator::with_seed(11);
    let tab_paused = next_tab(&mut ids);
    let tab_playing = next_tab(&mut ids);

    let (tx, rx) = async_channel::bounded(8);
    let ctrl = MprisController::with_command_channel(MediaConfig::default(), tx);

    ctrl.update_tab(MediaTabState::new(
        tab_paused,
        false,
        MediaPlaybackStatus::Paused,
        "Paused Podcast",
    ));
    ctrl.update_tab(MediaTabState::new(
        tab_playing,
        false,
        MediaPlaybackStatus::Playing,
        "Live Stream",
    ));

    // Playing tab takes priority over Paused tab.
    assert_eq!(ctrl.snapshot().active_tab_id, Some(tab_playing));
    assert_eq!(
        ctrl.handle_pause(),
        Some(MprisCommand::Pause {
            tab_id: tab_playing
        })
    );
    assert_eq!(
        rx.try_recv().unwrap(),
        MprisCommand::Pause {
            tab_id: tab_playing
        }
    );

    // Closing the playing tab cleanly falls back to the remaining paused tab.
    ctrl.remove_tab(tab_playing);
    let after_close = ctrl.snapshot();
    assert_eq!(after_close.active_tab_id, Some(tab_paused));
    assert_eq!(after_close.playback_status, MediaPlaybackStatus::Paused);
    assert!(after_close.can_control);

    // Disabling MPRIS in config suppresses all playback immediately.
    ctrl.set_config(MediaConfig {
        mpris: false,
        ..MediaConfig::default()
    });
    assert_eq!(ctrl.playback_status(), MediaPlaybackStatus::Stopped);
    assert!(!ctrl.can_control());
    assert!(ctrl.metadata().is_empty());
    assert!(ctrl.handle_play().is_none());
}

#[test]
fn which_key_rejects_all_super_digits_and_supports_explicit_non_digit_override() {
    let mut globals = BTreeMap::new();
    for digit in '0'..='9' {
        globals.insert(
            format!("Super+{digit}"),
            GlobalKeyBinding {
                label: format!("Digit {digit}"),
                action: "tab.open".to_owned(),
                args: BTreeMap::new(),
                override_omarchy: true,
            },
        );
    }
    // Non-digit protected binding allowed ONLY with explicit opt-in override_omarchy = true.
    let mut args = BTreeMap::new();
    args.insert("url".to_owned(), serde_json::json!("https://github.com"));
    globals.insert(
        "Super+Shift+B".to_owned(),
        GlobalKeyBinding {
            label: "Omasium GitHub".to_owned(),
            action: "tab.open".to_owned(),
            args,
            override_omarchy: true,
        },
    );

    let exported = export_which_key_shortcuts(&globals, &BTreeSet::new(), false);
    assert_eq!(exported.entries.len(), 1);
    assert_eq!(exported.skipped.len(), 10);
    let entry = exported.find_by_chord("Super+Shift+B").unwrap();
    assert!(entry.command.contains("omasium call tab.open --args "));
    assert!(exported.to_json().unwrap().contains("Omasium GitHub"));
}

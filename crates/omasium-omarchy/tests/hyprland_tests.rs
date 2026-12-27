use omasium_config::{OmasiumConfig, PeekConfig, PipConfig, PipCorner, RoutingRuleConfig};
use omasium_core::{UlidGenerator, WindowId};
use omasium_omarchy::{
    DesktopTopologyTracker, FocusOutcome, HyprlandClient, HyprlandEvent, HyprlandSocketPaths,
    MockHyprlandTransport, OMASIUM_APP_ID, OMASIUM_PEEK_APP_ID, OMASIUM_PIP_APP_ID,
    OmasiumHyprlandRules, PASSKEYS_DIALOG_TITLE_REGEX, RoundingProvider, TopologyEffect,
    TrackedWindowBinding, UnixHyprlandTransport, WindowFocusTarget, parse_hyprland_event_line,
};
use omasium_routing::{ExternalLinkRequest, RouteDecision, RoutingContext, RoutingEngine};
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::thread;
use tempfile::TempDir;

#[test]
fn degrades_gracefully_when_hyprland_is_absent() {
    let client = HyprlandClient::new(MockHyprlandTransport::unavailable());
    assert!(!client.is_available());
    assert_eq!(client.active_window_class(), None);
    assert_eq!(client.query_appearance(), None);
    assert_eq!(
        client
            .focus_omasium_window(&WindowFocusTarget::Address("0xdeadbeef".to_owned()))
            .unwrap(),
        FocusOutcome::CompositorUnavailable
    );

    let req = client.enrich_external_link_request(ExternalLinkRequest::new("https://example.com"));
    assert_eq!(req.source_app, None);
}

#[test]
fn active_window_class_feeds_omasium_routing_source_app_rules() {
    let mock = MockHyprlandTransport::new();
    mock.set_response(
        "j/activewindow",
        r#"{
            "address": "0x55aa1234",
            "class": "slack",
            "initialClass": "Slack",
            "title": "Slack | #design",
            "pid": 4242,
            "workspace": { "id": 4, "name": "4" },
            "monitor": 0
        }"#,
    );

    let client = HyprlandClient::new(mock);
    assert_eq!(client.active_window_class().as_deref(), Some("slack"));

    // Verify end-to-end integration with `omasium-routing`'s `source_app` matcher.
    let mut cfg = OmasiumConfig::default();
    cfg.routing.rules.push(RoutingRuleConfig {
        host: Some("*.figma.com".to_owned()),
        path: None,
        source_app: Some("slack".to_owned()),
        scheme: None,
        workspace: "ginger".to_owned(),
        profile: Some("Studio".to_owned()),
        focus: None,
    });

    let req = client
        .enrich_external_link_request(ExternalLinkRequest::new("https://www.figma.com/file/abc"));
    assert_eq!(req.source_app.as_deref(), Some("slack"));

    let engine = RoutingEngine::new(cfg, Vec::new());
    let explanation = engine
        .evaluate_external_link(&req, &RoutingContext::default())
        .unwrap();
    match explanation.decision {
        RouteDecision::OpenTab {
            workspace, profile, ..
        } => {
            assert_eq!(workspace.as_deref(), Some("ginger"));
            assert_eq!(profile, "Studio");
        }
        other => panic!("expected OpenTab routed to ginger/Studio, got {other:?}"),
    }

    // Empty `{}` active window JSON degrades to `None` cleanly.
    client.transport().set_response("j/activewindow", "{}");
    assert_eq!(client.active_window().unwrap(), None);
    assert_eq!(client.active_window_class(), None);
}

#[test]
fn queries_monitors_workspaces_clients_rounding_and_focuses_existing_window() {
    let mock = MockHyprlandTransport::new();
    mock.set_response(
        "j/monitors",
        r#"[{
            "id": 0, "name": "eDP-1", "description": "Apple Retina",
            "make": "Apple", "model": "Retina", "serial": "APL001",
            "width": 3456, "height": 2234, "refreshRate": 120.0,
            "x": 0, "y": 0, "activeWorkspace": { "id": 2, "name": "2" },
            "scale": 2.0, "focused": true, "disabled": false
        }]"#,
    );
    mock.set_response(
        "j/workspaces",
        r#"[{
            "id": 2, "name": "2", "monitor": "eDP-1", "monitorID": 0,
            "windows": 2, "hasfullscreen": false,
            "lastwindow": "0xabc100", "lastwindowtitle": "PR #482"
        }]"#,
    );
    mock.set_response(
        "j/clients",
        r#"[
            {
                "address": "0xabc100", "mapped": true, "hidden": false,
                "at": [10, 40], "size": [1200, 900],
                "workspace": { "id": 2, "name": "2" },
                "floating": false, "pinned": false, "monitor": 0,
                "class": "omasium", "initialClass": "omasium",
                "title": "PR #482 — Omasium", "pid": 9001, "focusHistoryID": 1
            },
            {
                "address": "0xdef200", "mapped": true, "hidden": false,
                "at": [0, 0], "size": [1000, 800],
                "workspace": { "id": 1, "name": "1" },
                "floating": false, "pinned": false, "monitor": 0,
                "class": "com.mitchellh.ghostty", "initialClass": "ghostty",
                "title": "shell", "pid": 1000, "focusHistoryID": 0
            }
        ]"#,
    );
    mock.set_response(
        "j/getoption decoration:rounding",
        r#"{"option": "decoration:rounding", "int": 10, "set": true}"#,
    );
    mock.set_response(
        "j/getoption general:border_size",
        r#"{"option": "general:border_size", "int": 2, "set": true}"#,
    );

    let client = HyprlandClient::new(mock);
    let monitors = client.monitors().unwrap();
    assert_eq!(monitors.len(), 1);
    assert_eq!(monitors[0].stable_identity(), "Apple:Retina:APL001");

    let workspaces = client.workspaces().unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].id, 2);

    let omasium = client.omasium_clients().unwrap();
    assert_eq!(omasium.len(), 1);
    assert_eq!(omasium[0].address, "0xabc100");

    let appearance = client.query_appearance().unwrap();
    assert_eq!(appearance.rounding, 10);
    assert_eq!(appearance.border_size, 2);

    // Cross-window Ctrl+K focuses existing Omasium window cleanly.
    let outcome = client
        .focus_omasium_window(&WindowFocusTarget::AppIdOnWorkspace {
            app_id: OMASIUM_APP_ID.to_owned(),
            workspace_id: Some(2),
        })
        .unwrap();
    assert_eq!(
        outcome,
        FocusOutcome::Focused {
            address: "0xabc100".to_owned(),
            workspace_id: 2,
            monitor_id: 0,
        }
    );
    assert!(
        client
            .transport()
            .recorded_commands()
            .iter()
            .any(|cmd| cmd == "dispatch focuswindow address:0xabc100")
    );

    // Rejects command injection attempts in window address.
    assert!(
        client
            .focus_window_by_address("0xabc100; dispatch exec evil")
            .is_err()
    );
}

#[test]
fn real_unix_socket_round_trip_for_command_and_event_sockets() {
    let dir = TempDir::new().unwrap();
    let paths = HyprlandSocketPaths::from_runtime_and_signature(dir.path(), "test-sig");
    std::fs::create_dir_all(paths.command_socket.parent().unwrap()).unwrap();

    let cmd_listener = UnixListener::bind(&paths.command_socket).unwrap();
    let evt_listener = UnixListener::bind(&paths.event_socket).unwrap();

    let cmd_thread = thread::spawn(move || {
        let (mut stream, _) = cmd_listener.accept().unwrap();
        let mut buf = [0u8; 128];
        let n = stream.read(&mut buf).unwrap();
        let req = String::from_utf8_lossy(&buf[..n]);
        assert_eq!(req, "j/activewindow");
        stream
            .write_all(br#"{"address":"0x777","class":"t3-code","title":"T3 Code"}"#)
            .unwrap();
    });

    let evt_thread = thread::spawn(move || {
        let (mut stream, _) = evt_listener.accept().unwrap();
        stream
            .write_all(
                b"workspacev2>>3,3\nmonitorremovedv2>>1,DP-1,Dell U2723QE\nconfigreloaded>>\n",
            )
            .unwrap();
    });

    let client = HyprlandClient::new(UnixHyprlandTransport::with_paths(paths));
    assert!(client.is_available());
    assert_eq!(client.active_window_class().as_deref(), Some("t3-code"));

    let events: Vec<HyprlandEvent> = client
        .subscribe_events()
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        events,
        vec![
            HyprlandEvent::WorkspaceV2 {
                id: 3,
                name: "3".to_owned(),
            },
            HyprlandEvent::MonitorRemovedV2 {
                id: 1,
                name: "DP-1".to_owned(),
                description: "Dell U2723QE".to_owned(),
            },
            HyprlandEvent::ConfigReloaded,
        ]
    );

    cmd_thread.join().unwrap();
    evt_thread.join().unwrap();
}

#[test]
fn monitor_hotplug_never_switches_profiles_or_spawns_duplicate_windows() {
    let mut tracker = DesktopTopologyTracker::new();
    let mut ids = UlidGenerator::with_seed(1);
    let win_main = WindowId::from_ulid(ids.generate(1_700_000_000_001));
    let win_studio = WindowId::from_ulid(ids.generate(1_700_000_000_002));

    tracker.apply_event(&HyprlandEvent::MonitorAddedV2 {
        id: 0,
        name: "eDP-1".to_owned(),
        description: "Laptop Panel".to_owned(),
    });
    tracker.apply_event(&HyprlandEvent::MonitorAddedV2 {
        id: 1,
        name: "DP-1".to_owned(),
        description: "Dell U2723QE".to_owned(),
    });

    tracker.register_window(TrackedWindowBinding {
        window_id: win_main,
        hyprland_address: "0x111".to_owned(),
        actual_profile: "Main".to_owned(),
        workspace_name: Some("shell".to_owned()),
        preferred_display: Some("Laptop Panel".to_owned()),
        local_slot: Some(2),
        current_hyprland_workspace: Some("2".to_owned()),
        preferred_display_detached: false,
    });
    tracker.register_window(TrackedWindowBinding {
        window_id: win_studio,
        hyprland_address: "0x222".to_owned(),
        actual_profile: "Studio".to_owned(),
        workspace_name: Some("ginger".to_owned()),
        preferred_display: Some("Dell U2723QE".to_owned()),
        local_slot: Some(3),
        current_hyprland_workspace: Some("3".to_owned()),
        preferred_display_detached: false,
    });

    // Unplug external monitor hosting Studio/ginger.
    let unplug = tracker
        .apply_event(&parse_hyprland_event_line("monitorremovedv2>>1,DP-1,Dell U2723QE").unwrap());
    assert_eq!(
        unplug,
        TopologyEffect::MonitorDisconnected {
            name: "DP-1".to_owned(),
            affected_windows: vec![win_studio],
        }
    );
    // Studio window retains its exact profile and workspace link; only display marked detached.
    let studio_binding = tracker.window(win_studio).unwrap();
    assert_eq!(studio_binding.actual_profile, "Studio");
    assert_eq!(studio_binding.workspace_name.as_deref(), Some("ginger"));
    assert!(studio_binding.preferred_display_detached);

    // Switching desktop workspaces must NEVER spawn a browser window.
    let switch = tracker.apply_event(&parse_hyprland_event_line("workspacev2>>2,2").unwrap());
    assert_eq!(
        switch,
        TopologyEffect::WorkspaceChanged {
            workspace_name: "2".to_owned(),
            should_spawn_window: false,
        }
    );

    // Hyprland relocating the window to workspace 1 preserves `Studio`.
    let moved = tracker.apply_event(&parse_hyprland_event_line("movewindowv2>>0x222,1,1").unwrap());
    assert_eq!(
        moved,
        TopologyEffect::WindowMoved {
            window_id: win_studio,
            workspace_name: "1".to_owned(),
            preserved_profile: "Studio".to_owned(),
        }
    );
    assert_eq!(tracker.window(win_studio).unwrap().actual_profile, "Studio");

    // Reconnecting the external monitor (even on a different connector DP-2!) reattaches by stable description.
    let replug = tracker.apply_event(&HyprlandEvent::MonitorAddedV2 {
        id: 2,
        name: "DP-2".to_owned(),
        description: "Dell U2723QE".to_owned(),
    });
    assert_eq!(
        replug,
        TopologyEffect::MonitorConnected {
            name: "DP-2".to_owned(),
            identity: "Dell U2723QE".to_owned(),
            reattached_windows: vec![win_studio],
        }
    );
    assert!(
        !tracker
            .window(win_studio)
            .unwrap()
            .preferred_display_detached
    );
    assert_eq!(tracker.window(win_studio).unwrap().actual_profile, "Studio");
    assert_eq!(tracker.window(win_main).unwrap().actual_profile, "Main");
}

#[test]
fn generates_validated_omarchy_lua_and_hyprland_057_rules() {
    let rules = OmasiumHyprlandRules::from_configs(
        &PeekConfig::default(),
        &PipConfig {
            corner: PipCorner::BottomRight,
            ..PipConfig::default()
        },
    );

    let lua = rules.render_omarchy_lua().unwrap();
    assert!(lua.contains(&format!("class = \"^{OMASIUM_PEEK_APP_ID}$\"")));
    assert!(lua.contains("size = { 960, 680 }"));
    assert!(lua.contains("center = true"));
    assert!(lua.contains(&format!("class = \"^{OMASIUM_PIP_APP_ID}$\"")));
    assert!(lua.contains("tag = \"+pip\""));
    assert!(lua.contains("pin = true"));
    assert!(lua.contains("size = { 600, 338 }"));
    assert!(lua.contains("keep_aspect_ratio = true"));
    assert!(lua.contains("border_size = 0"));
    assert!(lua.contains("[\"hyprbars:no_bar\"] = true"));
    assert!(lua.contains("(monitor_h-window_h-40)"));
    assert!(lua.contains(&format!("title = \"{PASSKEYS_DIALOG_TITLE_REGEX}\"")));

    let conf = rules.render_hyprland_057_conf().unwrap();
    assert!(conf.contains("match:class = ^omasium-peek$"));
    assert!(conf.contains("size = 960 680"));
    assert!(conf.contains("match:class = ^omasium-pip$"));
    assert!(conf.contains("tag = +pip"));
    assert!(conf.contains("pin = on"));
    assert!(conf.contains("keep_aspect_ratio = on"));
    assert!(conf.contains("match:title = ^(Passkeys & Security Keys)$"));

    // Invalid rule (control char / injection or undersized geometry) rejected cleanly.
    let bad = OmasiumHyprlandRules {
        peek_app_id: "omasium-peek;exec evil".to_owned(),
        ..OmasiumHyprlandRules::default()
    };
    assert!(bad.render_omarchy_lua().is_err());

    let tiny = OmasiumHyprlandRules {
        pip_size: [100, 50],
        ..OmasiumHyprlandRules::default()
    };
    assert!(tiny.render_hyprland_057_conf().is_err());

    // Verify all 4 PiP corners & pin=false rendering cleanly.
    for (corner, expected_fragment) in [
        (PipCorner::TopRight, "(monitor_h*0.04)"),
        (PipCorner::BottomRight, "(monitor_h-window_h-40)"),
        (PipCorner::TopLeft, "\"40\", \"(monitor_h*0.04)\""),
        (PipCorner::BottomLeft, "\"40\", \"(monitor_h-window_h-40)\""),
    ] {
        let r = OmasiumHyprlandRules::from_configs(
            &PeekConfig::default(),
            &PipConfig {
                corner,
                pin_across_workspaces: false,
                ..PipConfig::default()
            },
        );
        let rendered = r.render_omarchy_lua().unwrap();
        assert!(
            rendered.contains(expected_fragment),
            "missing {expected_fragment} in {rendered}"
        );
        assert!(rendered.contains("pin = false"));
    }
}

#[test]
fn focus_not_found_and_event_line_parser_edge_cases() {
    let mock = MockHyprlandTransport::new();
    mock.set_response("j/clients", "[]");
    let client = HyprlandClient::new(mock);

    assert_eq!(
        client
            .focus_omasium_window(&WindowFocusTarget::Address("0x999".to_owned()))
            .unwrap(),
        FocusOutcome::NotFound
    );
    assert!(client.focus_workspace(0).is_err());
    assert!(client.focus_workspace(-2).is_err());

    assert_eq!(
        parse_hyprland_event_line("activewindow>>ghostty,nvim"),
        Some(HyprlandEvent::ActiveWindow {
            class: "ghostty".to_owned(),
            title: "nvim".to_owned(),
        })
    );
    assert_eq!(
        parse_hyprland_event_line("openwindow>>abc123,2,omasium-peek,Lookup"),
        Some(HyprlandEvent::OpenWindow {
            address: "0xabc123".to_owned(),
            workspace: "2".to_owned(),
            class: "omasium-peek".to_owned(),
            title: "Lookup".to_owned(),
        })
    );
    assert_eq!(parse_hyprland_event_line("not-an-event-line"), None);
}

#[test]
fn focus_omasium_window_no_warp_batches_cursor_no_warps_when_disabled() {
    let mock = MockHyprlandTransport::new();
    mock.set_response(
        "j/clients",
        r#"[{
            "address": "0xabc100", "mapped": true, "hidden": false,
            "at": [10, 40], "size": [1200, 900],
            "workspace": { "id": 2, "name": "2" },
            "floating": false, "pinned": false, "monitor": 0,
            "class": "omasium", "initialClass": "omasium",
            "title": "Omasium", "pid": 9001, "focusHistoryID": 1
        }]"#,
    );
    mock.set_response(
        "j/getoption cursor:no_warps",
        r#"{"option": "cursor:no_warps", "bool": false, "set": false}"#,
    );
    mock.set_response(
        "[[BATCH]]keyword cursor:no_warps 1;dispatch focuswindow address:0xabc100;keyword cursor:no_warps 0",
        "ok\n\n\nok\n\n\nok",
    );

    let client = HyprlandClient::new(mock);
    assert!(!client.cursor_no_warps().unwrap());
    let outcome = client
        .focus_omasium_window_no_warp(&WindowFocusTarget::Address("0xabc100".to_owned()))
        .unwrap();
    assert_eq!(
        outcome,
        FocusOutcome::Focused {
            address: "0xabc100".to_owned(),
            workspace_id: 2,
            monitor_id: 0,
        }
    );
    assert!(
        client
            .transport()
            .recorded_commands()
            .iter()
            .any(|cmd| cmd
                == "[[BATCH]]keyword cursor:no_warps 1;dispatch focuswindow address:0xabc100;keyword cursor:no_warps 0")
    );

    // When the user already enabled `cursor:no_warps = true`, keep it untouched and issue a plain focuswindow.
    client.transport().set_response(
        "j/getoption cursor:no_warps",
        r#"{"option": "cursor:no_warps", "bool": true, "set": true}"#,
    );
    assert!(client.cursor_no_warps().unwrap());
    client.focus_window_by_address_no_warp("0xabc100").unwrap();
    assert!(
        client
            .transport()
            .recorded_commands()
            .iter()
            .any(|cmd| cmd == "dispatch focuswindow address:0xabc100")
    );

    // Injection attempts must still be rejected cleanly.
    assert!(
        client
            .focus_window_by_address_no_warp("0xabc100; dispatch exec evil")
            .is_err()
    );
}

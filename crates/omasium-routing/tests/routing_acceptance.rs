use omasium_config::{
    ExternalLinkFocus, OmasiumConfig, RoutingAmbiguousPolicy, RoutingInternalPolicy,
    RoutingRuleConfig, WorkspaceConfig,
};
use omasium_core::{BrowserState, FakeClock, OpenTabOptions, TabId, UlidGenerator, WindowId};
use omasium_engine::FakeEngine;
use omasium_routing::{
    CROSS_PROFILE_TOAST_DURATION_MS, ExternalLinkRequest, OAuthTriggerKind, OneClickRulePlan,
    OpenTabInfo, OpenWindowInfo, RouteDecision, RouteExplanation, RoutingContext, RoutingEngine,
    RoutingError, RoutingTomlStore, RuleSource, SiteRuleScope, format_lua_rule_snippet,
    plan_one_click_site_rule, run_stage1_hygiene,
};
use std::sync::Arc;
use tempfile::TempDir;

fn sample_multi_profile_config() -> OmasiumConfig {
    let mut cfg = OmasiumConfig {
        workspaces: vec![
            WorkspaceConfig {
                name: "shell".into(),
                profile: None, // inherits Main
                project: None,
                desktop: None,
                pins: Vec::new(),
                cleanup: None,
            },
            WorkspaceConfig {
                name: "ginger".into(),
                profile: Some("Studio".into()),
                project: None,
                desktop: None,
                pins: Vec::new(),
                cleanup: None,
            },
        ],
        ..OmasiumConfig::default()
    };
    cfg.routing.rules = vec![
        RoutingRuleConfig {
            host: Some("github.com".into()),
            path: Some("/ginger/*".into()),
            source_app: None,
            scheme: None,
            workspace: "ginger".into(),
            profile: None, // inherits Studio from workspace config
            focus: None,
        },
        RoutingRuleConfig {
            host: Some("linear.app".into()),
            path: Some("/ginger-media/*".into()),
            source_app: None,
            scheme: None,
            workspace: "ginger".into(),
            profile: None,
            focus: None,
        },
        RoutingRuleConfig {
            host: Some("localhost".into()),
            path: None,
            source_app: None,
            scheme: None,
            workspace: "active".into(),
            profile: None,
            focus: None,
        },
        RoutingRuleConfig {
            host: Some("*.figma.com".into()),
            path: None,
            source_app: Some("slack".into()),
            scheme: None,
            workspace: "ginger".into(),
            profile: None,
            focus: Some(ExternalLinkFocus::Activate),
        },
        RoutingRuleConfig {
            host: None,
            path: None,
            source_app: None,
            scheme: Some("mailto".into()),
            workspace: "shell".into(),
            profile: Some("Main".into()),
            focus: Some(ExternalLinkFocus::Background),
        },
    ];
    cfg
}

fn make_ids() -> (WindowId, WindowId, WindowId, TabId, TabId) {
    let mut g = UlidGenerator::with_seed(555);
    let ts = 1_797_465_600_000;
    (
        WindowId::from_ulid(g.generate(ts)),
        WindowId::from_ulid(g.generate(ts + 1)),
        WindowId::from_ulid(g.generate(ts + 2)),
        TabId::from_ulid(g.generate(ts + 3)),
        TabId::from_ulid(g.generate(ts + 4)),
    )
}

#[test]
fn stage1_hygiene_unwraps_facebook_reddit_outlook_slack_and_strips_tracking_before_matching() {
    let (win_shell, win_ginger, _, _, _) = make_ids();
    let ctx = RoutingContext {
        windows: vec![
            OpenWindowInfo {
                window_id: win_shell,
                profile_name: "Main".into(),
                workspace_name: Some("shell".into()),
                is_private: false,
                is_focused: true,
                recency_rank: 0,
            },
            OpenWindowInfo {
                window_id: win_ginger,
                profile_name: "Studio".into(),
                workspace_name: Some("ginger".into()),
                is_private: false,
                is_focused: false,
                recency_rank: 1,
            },
        ],
        ..RoutingContext::default()
    };

    let engine = RoutingEngine::new(sample_multi_profile_config(), Vec::new());

    // 1. Facebook redirect wrapper + UTM + fbclid (`docs/routing-peek.md` §5 CLI example!)
    let fb_wrapped = "https://l.facebook.com/l.php?u=https%3A%2F%2Fgithub.com%2Fginger%2Fapi%2Fpull%2F42%3Futm_source%3Dslack%26fbclid%3Dfb999";
    let exp = engine.test_route(fb_wrapped, Some("slack"), &ctx).unwrap();
    assert!(!exp.routed_to_little_omasium);
    assert_eq!(exp.stage1_hygiene.unwrapped_hops.len(), 1);
    assert_eq!(
        exp.stage1_hygiene.unwrapped_hops[0].wrapper_host,
        "l.facebook.com"
    );
    assert_eq!(
        exp.stage1_hygiene.cleaned_url,
        "https://github.com/ginger/api/pull/42"
    );
    assert_eq!(
        exp.stage1_hygiene.stripped_params,
        vec!["utm_source", "fbclid"]
    );
    assert!(matches!(
        &exp.decision,
        RouteDecision::OpenTab {
            window_id: Some(wid),
            workspace: Some(ws),
            profile,
            url,
            ..
        } if *wid == win_ginger
            && ws == "ginger"
            && profile == "Studio"
            && url == "https://github.com/ginger/api/pull/42"
    ));

    // Cross-profile 2 s undoable toast MUST fire (`Main` -> `Studio`)!
    let toast = exp
        .cross_profile_toast
        .as_ref()
        .expect("cross-profile toast must fire on Main -> Studio route");
    assert_eq!(toast.duration_ms, CROSS_PROFILE_TOAST_DURATION_MS);
    assert_eq!(toast.from_profile, "Main");
    assert_eq!(toast.to_profile, "Studio");
    assert_eq!(toast.message, "Routed to ginger · Studio");
    assert_eq!(toast.undo_label, "Move to Main");

    // Structured JSON round-trip (`omasium route test --json`)!
    let json = exp.to_json_pretty().unwrap();
    let reparsed: RouteExplanation = serde_json::from_str(&json).unwrap();
    assert_eq!(reparsed, exp);

    // 2. Outlook SafeLinks + Reddit out.reddit.com + gclid/msclkid!
    let outlook = "https://eur01.safelinks.protection.outlook.com/?url=https%3A%2F%2Fout.reddit.com%2F%3Furl%3Dhttps%253A%252F%252Fwww.figma.com%252Ffile%252Fabc%253Fgclid%253Dg1%2526msclkid%253Dm2&data=05";
    let exp2 = engine.test_route(outlook, Some("Slack"), &ctx).unwrap();
    assert_eq!(exp2.stage1_hygiene.unwrapped_hops.len(), 2);
    assert_eq!(
        exp2.stage1_hygiene.cleaned_url,
        "https://www.figma.com/file/abc"
    );
    assert_eq!(
        exp2.stage1_hygiene.stripped_params,
        vec!["gclid", "msclkid"]
    );
    assert!(matches!(
        exp2.decision,
        RouteDecision::OpenTab {
            workspace: Some(ref ws),
            ref profile,
            ..
        } if ws == "ginger" && profile == "Studio"
    ));

    // 3. Dangerous schemes rejected both directly AND hidden inside bounce wrappers!
    assert!(matches!(
        run_stage1_hygiene("javascript:alert(1)"),
        Err(RoutingError::BlockedUrlScheme { .. })
    ));
    assert!(matches!(
        run_stage1_hygiene("https://l.facebook.com/l.php?u=javascript%3Aalert(1)"),
        Err(RoutingError::BlockedUrlScheme { .. })
    ));
}

#[test]
fn stage2_oauth_callback_guard_intercepts_before_user_rules_and_handles_multi_profile_ambiguity() {
    let (win_shell, win_ginger, win_priv, _, _) = make_ids();
    let mut cfg = sample_multi_profile_config();
    // Add aggressive rules that would otherwise misroute github.com & linear.app to `ginger` (`Studio`).
    cfg.routing.rules.insert(
        0,
        RoutingRuleConfig {
            host: Some("github.com".into()),
            path: None,
            source_app: None,
            scheme: None,
            workspace: "ginger".into(),
            profile: Some("Studio".into()),
            focus: None,
        },
    );
    cfg.routing.rules.insert(
        1,
        RoutingRuleConfig {
            host: Some("127.0.0.1".into()),
            path: None,
            source_app: None,
            scheme: None,
            workspace: "ginger".into(),
            profile: Some("Studio".into()),
            focus: None,
        },
    );

    let engine = RoutingEngine::new(cfg, Vec::new());

    // Single human profile open (+ a focused Private window that MUST be ignored!)
    let single_profile_ctx = RoutingContext {
        windows: vec![
            OpenWindowInfo {
                window_id: win_priv,
                profile_name: "Private".into(),
                workspace_name: None,
                is_private: true,
                is_focused: true,
                recency_rank: 0,
            },
            OpenWindowInfo {
                window_id: win_shell,
                profile_name: "Main".into(),
                workspace_name: Some("shell".into()),
                is_private: false,
                is_focused: false,
                recency_rank: 1,
            },
        ],
        ..RoutingContext::default()
    };

    let oauth_cases = [
        (
            "http://localhost:8765/callback?code=xyz&state=abc",
            OAuthTriggerKind::LoopbackCallback,
        ),
        (
            "http://127.0.0.1:43210/oauth2/callback?code=123",
            OAuthTriggerKind::LoopbackCallback,
        ),
        (
            "http://[::1]:9000/auth/callback?code=ipv6",
            OAuthTriggerKind::LoopbackCallback,
        ),
        (
            "https://github.com/login/oauth/authorize?client_id=ghcli&redirect_uri=http%3A%2F%2Flocalhost%3A8765%2Fcb",
            OAuthTriggerKind::LoopbackRedirectUri,
        ),
        (
            "https://github.com/login/device",
            OAuthTriggerKind::DeviceLogin,
        ),
        (
            "https://linear.app/oauth/authorize?client_id=lin123",
            OAuthTriggerKind::AuthorizeEndpoint,
        ),
    ];

    for (url, expected_kind) in oauth_cases {
        let exp = engine
            .test_route(url, Some("ghostty"), &single_profile_ctx)
            .unwrap();
        assert!(!exp.routed_to_little_omasium);
        assert!(
            exp.stage2_oauth_guard.triggered,
            "OAuth guard missed `{url}`"
        );
        assert_eq!(exp.stage2_oauth_guard.kind, Some(expected_kind));
        assert!(exp.stage3_rule_match.skipped_by_oauth_guard);
        assert_eq!(exp.stage3_rule_match.evaluated_lua_rules, 0);
        assert!(
            matches!(
                &exp.decision,
                RouteDecision::OAuthActiveProfile {
                    window_id: Some(wid),
                    profile,
                    ..
                } if *wid == win_shell && profile == "Main"
            ),
            "expected OAuthActiveProfile(Main) for `{url}`, got {:?}",
            exp.decision
        );
    }

    // Multiple human profiles open (`Main` + `Studio`) -> MUST emit `OAuthAskProfile`!
    let multi_profile_ctx = RoutingContext {
        windows: vec![
            OpenWindowInfo {
                window_id: win_shell,
                profile_name: "Main".into(),
                workspace_name: Some("shell".into()),
                is_private: false,
                is_focused: true,
                recency_rank: 0,
            },
            OpenWindowInfo {
                window_id: win_ginger,
                profile_name: "Studio".into(),
                workspace_name: Some("ginger".into()),
                is_private: false,
                is_focused: false,
                recency_rank: 1,
            },
        ],
        ..RoutingContext::default()
    };

    let ask_exp = engine
        .test_route(
            "https://github.com/login/device",
            Some("ghostty"),
            &multi_profile_ctx,
        )
        .unwrap();
    assert!(!ask_exp.routed_to_little_omasium);
    assert!(ask_exp.stage2_oauth_guard.triggered);
    match &ask_exp.decision {
        RouteDecision::OAuthAskProfile {
            candidates,
            active_profile,
            ..
        } => {
            assert_eq!(candidates.len(), 2);
            assert_eq!(candidates[0].shortcut_key, '1');
            assert_eq!(candidates[0].profile, "Main");
            assert_eq!(candidates[1].shortcut_key, '2');
            assert_eq!(candidates[1].profile, "Studio");
            assert_eq!(active_profile.as_deref(), Some("Main"));
        }
        other => panic!("expected OAuthAskProfile, got {other:?}"),
    }

    // Explicit `oauth_profile_hint` disambiguates multi-profile OAuth cleanly!
    let mut bound_ctx = multi_profile_ctx.clone();
    bound_ctx.oauth_profile_hint = Some("Studio".into());
    let bound_exp = engine
        .test_route(
            "https://github.com/login/device",
            Some("ghostty"),
            &bound_ctx,
        )
        .unwrap();
    assert!(matches!(
        bound_exp.decision,
        RouteDecision::OAuthActiveProfile {
            window_id: Some(wid),
            ref profile,
            ..
        } if wid == win_ginger && profile == "Studio"
    ));

    // Ordinary `http://localhost:3000/dashboard` MUST NOT falsely trigger OAuth guard!
    let local_dev = engine
        .test_route(
            "http://localhost:3000/dashboard",
            Some("t3-code"),
            &single_profile_ctx,
        )
        .unwrap();
    assert!(!local_dev.stage2_oauth_guard.triggered);
    assert!(matches!(
        local_dev.decision,
        RouteDecision::OpenTab {
            window_id: Some(wid),
            workspace: Some(ref ws),
            ref profile,
            ..
        } if wid == win_shell && ws == "shell" && profile == "Main"
    ));
}

#[test]
fn stage3_lua_over_toml_precedence_and_routing_toml_store_crud() {
    let tmp = TempDir::new().unwrap();
    let toml_path = tmp.path().join("routing.toml");
    let mut store = RoutingTomlStore::with_seed(&toml_path, 700);
    assert!(store.load_rules().unwrap().is_empty());

    // 1. Add 1-click site rules to `routing.toml` (`HostOnly` and `HostAndPathPrefix`).
    let r_conflict = store
        .add_site_rule_for_url(
            "https://github.com/ginger/api/pull/42?utm_source=email",
            SiteRuleScope::HostAndPathPrefix { segments: 1 },
            "shell", // conflicts with `config.lua` which sends `/ginger/*` to `ginger`!
            Some("Main".into()),
            None,
            1_797_465_600_000,
        )
        .unwrap();
    assert_eq!(r_conflict.host.as_deref(), Some("github.com"));
    assert_eq!(r_conflict.path.as_deref(), Some("/ginger/*"));

    let r_toml_only = store
        .add_site_rule_for_url(
            "https://notion.so/team/roadmap",
            SiteRuleScope::HostOnly,
            "ginger",
            None,
            Some(ExternalLinkFocus::Background),
            1_797_465_601_000,
        )
        .unwrap();
    assert_eq!(r_toml_only.host.as_deref(), Some("notion.so"));
    assert!(r_toml_only.path.is_none());

    // Reload from disk and verify exact persistence.
    let loaded = store.load_rules().unwrap();
    assert_eq!(loaded.len(), 2);

    // 2. Verify `config.lua` STRICTLY outranks `routing.toml`, while non-conflicting TOML rules match!
    let cfg = sample_multi_profile_config();
    let engine = RoutingEngine::from_config_and_store(cfg.clone(), &store).unwrap();
    assert_eq!(engine.effective_rules().len(), cfg.routing.rules.len() + 2);

    let (win_shell, win_ginger, _, _, _) = make_ids();
    let ctx = RoutingContext {
        windows: vec![
            OpenWindowInfo {
                window_id: win_shell,
                profile_name: "Main".into(),
                workspace_name: Some("shell".into()),
                is_private: false,
                is_focused: true,
                recency_rank: 0,
            },
            OpenWindowInfo {
                window_id: win_ginger,
                profile_name: "Studio".into(),
                workspace_name: Some("ginger".into()),
                is_private: false,
                is_focused: false,
                recency_rank: 1,
            },
        ],
        ..RoutingContext::default()
    };

    // Conflicting `github.com/ginger/*` MUST resolve to `config.lua` (`ginger` / `Studio`)!
    let lua_wins = engine
        .test_route("https://github.com/ginger/api/pull/99", None, &ctx)
        .unwrap();
    assert!(matches!(
        lua_wins
            .stage3_rule_match
            .matched
            .as_ref()
            .map(|m| &m.source),
        Some(RuleSource::LuaConfig { index: 0 })
    ));
    assert!(matches!(
        lua_wins.decision,
        RouteDecision::OpenTab {
            workspace: Some(ref ws),
            ref profile,
            ..
        } if ws == "ginger" && profile == "Studio"
    ));

    // Non-overridden `notion.so` falls through Lua rules and matches `routing.toml`!
    let toml_wins = engine
        .test_route("https://notion.so/team/roadmap", None, &ctx)
        .unwrap();
    assert!(matches!(
        toml_wins.stage3_rule_match.matched.as_ref().map(|m| &m.source),
        Some(RuleSource::RoutingToml { id, .. }) if id == &r_toml_only.id
    ));
    assert!(matches!(
        toml_wins.decision,
        RouteDecision::OpenTab {
            workspace: Some(ref ws),
            ref profile,
            focus: ExternalLinkFocus::Background,
            ..
        } if ws == "ginger" && profile == "Studio"
    ));

    // Scheme rule (`mailto:`) matches cleanly.
    let mailto = engine
        .test_route("mailto:team@omasium.dev", None, &ctx)
        .unwrap();
    assert!(matches!(
        mailto.decision,
        RouteDecision::OpenTab {
            workspace: Some(ref ws),
            ref profile,
            focus: ExternalLinkFocus::Background,
            ..
        } if ws == "shell" && profile == "Main"
    ));

    // Glob host `*.figma.com` MUST NOT match `evilfigma.com` or without `source_app = "slack"`.
    let no_slack = engine
        .test_route("https://www.figma.com/design/1", Some("ghostty"), &ctx)
        .unwrap();
    assert!(no_slack.stage3_rule_match.matched.is_none());
    let evil_figma = engine
        .test_route("https://evilfigma.com/design/1", Some("slack"), &ctx)
        .unwrap();
    assert!(evil_figma.stage3_rule_match.matched.is_none());

    // Path glob `/ginger/*` MUST NOT match `/gingerbread/readme`!
    let gingerbread = engine
        .test_route("https://github.com/gingerbread/readme", None, &ctx)
        .unwrap();
    assert!(gingerbread.stage3_rule_match.matched.is_none());

    // 3. 1-click plan offers copyable Lua snippet when `config.lua` defines `routing.rules`,
    //    and `SaveToRoutingToml` when `config.lua` has no `routing.rules`.
    let plan_with_lua = plan_one_click_site_rule(
        &cfg,
        "https://docs.rs/gpui/latest",
        SiteRuleScope::HostAndPathPrefix { segments: 1 },
        "shell",
        None,
        None,
    )
    .unwrap();
    match plan_with_lua {
        OneClickRulePlan::CopyLuaSnippet {
            rule, lua_snippet, ..
        } => {
            assert_eq!(rule.host.as_deref(), Some("docs.rs"));
            assert_eq!(rule.path.as_deref(), Some("/gpui/*"));
            assert_eq!(lua_snippet, format_lua_rule_snippet(&rule));
            assert!(lua_snippet.contains("host = \"docs.rs\""));
            assert!(lua_snippet.contains("path = \"/gpui/*\""));
            assert!(lua_snippet.contains("workspace = \"shell\""));
        }
        other => panic!("expected CopyLuaSnippet, got {other:?}"),
    }

    let empty_cfg = OmasiumConfig::default();
    let plan_without_lua = plan_one_click_site_rule(
        &empty_cfg,
        "https://docs.rs/gpui/latest",
        SiteRuleScope::HostOnly,
        "shell",
        None,
        None,
    )
    .unwrap();
    assert!(matches!(
        plan_without_lua,
        OneClickRulePlan::SaveToRoutingToml { .. }
    ));

    // 4. Remove rule by ID cleanly from `routing.toml`.
    assert!(store.remove_rule(&r_toml_only.id).unwrap());
    assert!(!store.remove_rule(&r_toml_only.id).unwrap());
    assert_eq!(store.load_rules().unwrap().len(), 1);
}

#[test]
fn stage4_exact_url_reuse_never_clobbers_drafts_private_or_cli_watched_tabs() {
    let clock = Arc::new(FakeClock::default());
    let mut state = BrowserState::with_clock(clock);
    let mut engine_stub = FakeEngine::new();

    let ws_shell = state.create_workspace("shell", None, None, None).unwrap();
    let win_shell = state.create_window(Some(ws_shell)).unwrap();
    let win_priv = state.create_private_window().unwrap();

    // Open a clean tab, a draft tab, a CLI-watched tab, and a Private tab with matching URLs.
    let t_clean = state
        .open_tab(
            win_shell,
            "https://docs.rs/gpui/latest/gpui/",
            OpenTabOptions::default(),
            &mut engine_stub,
        )
        .unwrap();
    let t_draft = state
        .open_tab(
            win_shell,
            "https://github.com/omacom/omasium/issues/new",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine_stub,
        )
        .unwrap();
    let t_watched = state
        .open_tab(
            win_shell,
            "https://ci.example.com/run/42",
            OpenTabOptions {
                activate: false,
                ..OpenTabOptions::default()
            },
            &mut engine_stub,
        )
        .unwrap();
    let _t_private = state
        .open_tab(
            win_priv,
            "https://private.example.com/secret",
            OpenTabOptions::default(),
            &mut engine_stub,
        )
        .unwrap();
    state.process_engine_events(&mut engine_stub).unwrap();

    state
        .set_tab_active_draft(t_draft, true, Some(&mut engine_stub))
        .unwrap();
    state
        .add_tab_loan(t_watched, "loan_agent_read", Some(&mut engine_stub))
        .unwrap();
    // Focus Private window so we ALSO verify Stage 4 skips Private window on fallback!
    state.focus_window(win_priv, &mut engine_stub).unwrap();
    state.process_engine_events(&mut engine_stub).unwrap();

    let ctx = RoutingContext::from_browser_state(&state);
    let routing = RoutingEngine::new(OmasiumConfig::default(), Vec::new());

    // 1. Exact-URL match on clean tab -> `ReuseTab`! (even with tracking params stripped)
    let reuse_exp = routing
        .test_route(
            "https://docs.rs/gpui/latest/gpui/?utm_source=t3",
            None,
            &ctx,
        )
        .unwrap();
    assert_eq!(reuse_exp.stage4_resolution.reused_tab_id, Some(t_clean));
    assert!(matches!(
        reuse_exp.decision,
        RouteDecision::ReuseTab {
            window_id,
            tab_id,
            ..
        } if window_id == win_shell && tab_id == t_clean
    ));

    // 2. Exact-URL match on tab with UNSAVED DRAFT -> MUST NOT clobber; opens fresh tab!
    let draft_exp = routing
        .test_route("https://github.com/omacom/omasium/issues/new", None, &ctx)
        .unwrap();
    assert_eq!(
        draft_exp.stage4_resolution.skipped_draft_tab_ids,
        vec![t_draft]
    );
    assert!(draft_exp.stage4_resolution.reused_tab_id.is_none());
    assert!(matches!(
        draft_exp.decision,
        RouteDecision::OpenTab {
            window_id: Some(wid),
            ..
        } if wid == win_shell
    ));

    // 3. Exact-URL match on CLI-watched tab -> MUST NOT hijack; opens fresh tab!
    let watched_exp = routing
        .test_route("https://ci.example.com/run/42", None, &ctx)
        .unwrap();
    assert_eq!(
        watched_exp.stage4_resolution.skipped_watched_tab_ids,
        vec![t_watched]
    );
    assert!(matches!(
        watched_exp.decision,
        RouteDecision::OpenTab { .. }
    ));

    // 4. Exact-URL match inside focused Private window -> MUST NOT reuse or target Private window!
    let priv_exp = routing
        .test_route("https://private.example.com/secret", None, &ctx)
        .unwrap();
    assert_eq!(priv_exp.stage4_resolution.skipped_private_windows, 1);
    assert!(matches!(
        priv_exp.decision,
        RouteDecision::OpenTab {
            window_id: Some(wid),
            ref profile,
            ..
        } if wid == win_shell && profile == "Main"
    ));
}

#[test]
fn stage4_on_ambiguous_ask_vs_last_active_and_non_hijacking_internal_hints() {
    let (win_shell, win_ginger, _, tab_a, _) = make_ids();
    let ctx_multi = RoutingContext {
        windows: vec![
            OpenWindowInfo {
                window_id: win_shell,
                profile_name: "Main".into(),
                workspace_name: Some("shell".into()),
                is_private: false,
                is_focused: true,
                recency_rank: 0,
            },
            OpenWindowInfo {
                window_id: win_ginger,
                profile_name: "Studio".into(),
                workspace_name: Some("ginger".into()),
                is_private: false,
                is_focused: false,
                recency_rank: 1,
            },
        ],
        tabs: vec![OpenTabInfo {
            tab_id: tab_a,
            window_id: win_shell,
            profile_name: "Main".into(),
            workspace_name: Some("shell".into()),
            url: "https://example.org/other".into(),
            is_private: false,
            has_unsaved_draft: false,
            has_active_cli_watch: false,
        }],
        ..RoutingContext::default()
    };

    // 1. Default `on_ambiguous = "last_active"` opens unmatched link directly in last active human window.
    let mut cfg = sample_multi_profile_config();
    cfg.routing.on_ambiguous = RoutingAmbiguousPolicy::LastActive;
    let engine_last = RoutingEngine::new(cfg.clone(), Vec::new());
    let exp_last = engine_last
        .evaluate_external_link(
            &ExternalLinkRequest::new("https://news.ycombinator.com/item?id=1")
                .with_focus_override(ExternalLinkFocus::Background),
            &ctx_multi,
        )
        .unwrap();
    assert!(exp_last.stage4_resolution.fallback_used);
    assert!(matches!(
        exp_last.decision,
        RouteDecision::OpenTab {
            window_id: Some(wid),
            workspace: Some(ref ws),
            ref profile,
            focus: ExternalLinkFocus::Background,
            ..
        } if wid == win_shell && ws == "shell" && profile == "Main"
    ));

    // 2. `on_ambiguous = "ask"` with multiple profiles open pops 1-key destination chooser!
    cfg.routing.on_ambiguous = RoutingAmbiguousPolicy::Ask;
    let engine_ask = RoutingEngine::new(cfg.clone(), Vec::new());
    let exp_ask = engine_ask
        .test_route("https://news.ycombinator.com/item?id=1", None, &ctx_multi)
        .unwrap();
    assert!(!exp_ask.routed_to_little_omasium);
    match &exp_ask.decision {
        RouteDecision::AskDestination {
            candidates,
            allow_peek,
            ..
        } => {
            assert!(*allow_peek);
            assert_eq!(candidates.len(), 2);
            assert_eq!(candidates[0].shortcut_key, '1');
            assert_eq!(candidates[0].label, "shell (Main)");
            assert_eq!(candidates[1].shortcut_key, '2');
            assert_eq!(candidates[1].label, "ginger (Studio)");
        }
        other => panic!("expected AskDestination, got {other:?}"),
    }

    // 3. Non-hijacking internal `Ctrl+K` hint evaluation (`apply_to_internal = "hint" | false`)!
    let hint = engine_ask
        .evaluate_internal_hint(
            "https://github.com/ginger/api/pull/42?utm_source=copy",
            Some("shell"),
            "Main",
        )
        .unwrap()
        .expect("internal hint expected when target workspace/profile differs");
    assert_eq!(hint.target_workspace, "ginger");
    assert_eq!(hint.target_profile, "Studio");
    assert_eq!(hint.badge_label, "→ ginger (Studio)");
    assert_eq!(hint.cleaned_url, "https://github.com/ginger/api/pull/42");

    // Already in `ginger` (`Studio`) -> NO redundant badge!
    assert!(
        engine_ask
            .evaluate_internal_hint(
                "https://github.com/ginger/api/pull/42",
                Some("ginger"),
                "Studio"
            )
            .unwrap()
            .is_none()
    );

    // OAuth URL -> NO cross-profile hint!
    assert!(
        engine_ask
            .evaluate_internal_hint("https://github.com/login/device", Some("shell"), "Main")
            .unwrap()
            .is_none()
    );

    // `apply_to_internal = false` (`Off`) -> ALWAYS `None`!
    let mut cfg_off = cfg;
    cfg_off.routing.apply_to_internal = RoutingInternalPolicy::Off;
    let engine_off = RoutingEngine::new(cfg_off, Vec::new());
    assert!(
        engine_off
            .evaluate_internal_hint(
                "https://github.com/ginger/api/pull/42",
                Some("shell"),
                "Main"
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn stage4_draft_skip_reuses_sibling_clean_tab_and_single_profile_ask_does_not_prompt() {
    let (win_shell, _, _, tab_draft, tab_clean) = make_ids();
    let ctx = RoutingContext {
        windows: vec![OpenWindowInfo {
            window_id: win_shell,
            profile_name: "Main".into(),
            workspace_name: Some("shell".into()),
            is_private: false,
            is_focused: true,
            recency_rank: 0,
        }],
        tabs: vec![
            OpenTabInfo {
                tab_id: tab_draft,
                window_id: win_shell,
                profile_name: "Main".into(),
                workspace_name: Some("shell".into()),
                url: "https://example.org/compose".into(),
                is_private: false,
                has_unsaved_draft: true,
                has_active_cli_watch: false,
            },
            OpenTabInfo {
                tab_id: tab_clean,
                window_id: win_shell,
                profile_name: "Main".into(),
                workspace_name: Some("shell".into()),
                url: "https://example.org/compose".into(),
                is_private: false,
                has_unsaved_draft: false,
                has_active_cli_watch: false,
            },
        ],
        ..RoutingContext::default()
    };

    let mut cfg = OmasiumConfig::default();
    cfg.routing.on_ambiguous = RoutingAmbiguousPolicy::Ask;
    let engine = RoutingEngine::new(cfg.clone(), Vec::new());

    // Skips draft tab and reuses the clean sibling tab!
    let exp = engine
        .test_route("https://example.org/compose", None, &ctx)
        .unwrap();
    assert_eq!(exp.stage4_resolution.skipped_draft_tab_ids, vec![tab_draft]);
    assert_eq!(exp.stage4_resolution.reused_tab_id, Some(tab_clean));
    assert!(matches!(
        exp.decision,
        RouteDecision::ReuseTab { tab_id, .. } if tab_id == tab_clean
    ));

    // Unmatched URL with only 1 profile open (`Main`) opens directly even when `on_ambiguous = "ask"`!
    let exp_single = engine
        .test_route("https://example.org/fresh", None, &ctx)
        .unwrap();
    assert!(matches!(
        exp_single.decision,
        RouteDecision::OpenTab {
            window_id: Some(wid),
            ref profile,
            ..
        } if wid == win_shell && profile == "Main"
    ));

    // Disabling `oauth_guard = false` allows Stage 3 rules to evaluate OAuth URLs.
    let mut cfg_no_guard = sample_multi_profile_config();
    cfg_no_guard.external_links.oauth_guard = false;
    cfg_no_guard.routing.rules.insert(
        0,
        RoutingRuleConfig {
            host: Some("github.com".into()),
            path: None,
            source_app: None,
            scheme: None,
            workspace: "ginger".into(),
            profile: Some("Studio".into()),
            focus: None,
        },
    );
    let no_guard_engine = RoutingEngine::new(cfg_no_guard, Vec::new());
    let bypassed = no_guard_engine
        .test_route("https://github.com/login/device", None, &ctx)
        .unwrap();
    assert!(!bypassed.stage2_oauth_guard.enabled);
    assert!(!bypassed.stage2_oauth_guard.triggered);
    assert!(!bypassed.stage3_rule_match.skipped_by_oauth_guard);
    assert!(matches!(
        bypassed.decision,
        RouteDecision::OpenTab {
            workspace: Some(ref ws),
            ref profile,
            ..
        } if ws == "ginger" && profile == "Studio"
    ));
}

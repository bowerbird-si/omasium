//! Resolve live targets at dispatch time, after any pending move or close.
use super::*;
use omasium_protocol::{ActionResponse, ActionStatus};
use serde_json::json;

pub(super) fn dispatch(mut envelope: BrokerRequestEnvelope, cx: &mut App) {
    let focused = cx.active_window().map(|w| w.window_id());
    let live: Vec<_> = cx
        .try_global::<OpenBrowserWindows>()
        .into_iter()
        .flat_map(|reg| &reg.entries)
        .filter_map(|(h, weak)| Some((*h, weak.upgrade()?)))
        .collect();
    let request = &mut envelope.request;
    let owner = envelope.caller.is_owner();
    if request.protocol_version != omasium_protocol::PROTOCOL_VERSION {
        let _ = envelope.reply_tx.send(ActionResponse::err(
            request,
            ActionStatus::Unsupported,
            "protocol_version_mismatch",
            "Unsupported protocol version",
        ));
        return;
    }
    let suspended = live
        .iter()
        .any(|(_, s)| s.read(cx).is_private_step_active());
    if suspended && request.action.as_str() != "capabilities" {
        let _ = envelope.reply_tx.send(ActionResponse::err(
            request,
            ActionStatus::Denied,
            "private_step_suspended",
            "Client access is paused during a Private Step",
        ));
        return;
    }
    if owner && let Some(alias) = request.action.as_str().strip_prefix("user.") {
        let cmd = live
            .iter()
            .find(|(h, _)| Some(h.window_id()) == focused)
            .or_else(|| live.first())
            .and_then(|(_, s)| s.read(cx).config_manager.config().commands.get(alias));
        let Some((action, args)) = cmd
            .and_then(|cmd| Some((cmd.action.as_deref()?, &cmd.args)))
            .filter(|(action, _)| !action.starts_with("user."))
        else {
            let _ = envelope.reply_tx.send(ActionResponse::err(
                request,
                ActionStatus::Unsupported,
                "unknown_command",
                "Unknown or unsupported user command",
            ));
            return;
        };
        request.action = omasium_protocol::ActionId::new(if action == "window.new" {
            "window.open"
        } else {
            action
        });
        request.args = json!(args);
    }
    if owner && matches!(request.action.as_str(), "launcher.list" | "launcher.focus") {
        if std::env::var("OMASIUM_LAUNCHER").as_deref() != Ok("1") {
            let _ = envelope.reply_tx.send(ActionResponse::err(
                request,
                ActionStatus::Denied,
                "launcher_disabled",
                "Start Omasium with OMASIUM_LAUNCHER=1 to enable tab discovery",
            ));
            return;
        }
        let builder = omasium_omarchy::LauncherIndexBuilder::enabled();
        let mut entries = Vec::new();
        for (_, s) in &live {
            let shell = s.read(cx);
            if shell.window_mode != WindowMode::Browser {
                continue;
            }
            let ctrl = &shell.controller;
            for row in builder.build_from_browser_state(ctrl.state()).entries {
                if row.window_id == ctrl.window_id()
                    && shell.supervision.session_for_tab(row.tab_id).is_none()
                {
                    entries.push(json!({"title":row.title,"origin":row.origin,"profile":row.profile_name,
                        "workspace":row.workspace_name,"tab_id":row.tab_id.to_string(),"window_id":row.window_id.to_string()}));
                }
            }
        }
        if request.action.as_str() == "launcher.list" {
            let _ = envelope
                .reply_tx
                .send(ActionResponse::ok(request, json!({"entries":entries})));
            return;
        }
        if !entries.iter().any(|e| {
            e["tab_id"].as_str() == request.target.tab_id.as_deref()
                && e["window_id"].as_str() == request.target.window_id.as_deref()
        }) {
            let _ = envelope.reply_tx.send(ActionResponse::err(
                request,
                ActionStatus::StaleTarget,
                "stale_selection",
                "The tab is no longer available",
            ));
            return;
        }
        request.action = omasium_protocol::ActionId::new("tab.focus");
    }
    if owner && request.action.as_str() == "app.open" {
        let url = request
            .args
            .get("url")
            .and_then(|s| s.as_str())
            .unwrap_or_default();
        let profile = request
            .args
            .get("app_profile")
            .and_then(|s| s.as_str())
            .unwrap_or("Main");
        let launch = match WebAppLaunch::resolve(url, profile) {
            Ok(app) => app,
            Err(err) => {
                let _ = envelope.reply_tx.send(ActionResponse::err(
                    request,
                    ActionStatus::Unsupported,
                    "invalid_app",
                    err,
                ));
                return;
            }
        };
        if let Some((handle, entity)) = live.iter().find(|(_, s)| {
            s.read(cx)
                .app_launch
                .as_ref()
                .is_some_and(|app| app.id == launch.id)
        }) {
            let id = entity.read(cx).controller.window_id().to_string();
            let response = match handle.update(cx, |_, w, _| w.activate_window()) {
                Ok(()) => ActionResponse::ok(
                    request,
                    json!({"window_id":id,"focused":true,"app_id":launch.id}),
                ),
                Err(_) => ActionResponse::err(
                    request,
                    ActionStatus::StaleTarget,
                    "window_unavailable",
                    "App closed during activation",
                ),
            };
            let _ = envelope.reply_tx.send(response);
        } else {
            open_omasium_window(
                Page::from_stored_url(url),
                Vec::new(),
                None,
                false,
                parse_render_preference_env(),
                None,
                WindowMode::App,
                None,
                Completion {
                    app: Some(launch),
                    reply: Some(envelope),
                    source: None,
                },
                cx,
            );
        }
        return;
    }
    if owner
        && !live
            .iter()
            .any(|(_, s)| s.read(cx).window_mode == WindowMode::Browser)
        && matches!(request.action.as_str(), "window.open" | "tab.open")
        && request.target.tab_id.is_none()
        && request.target.window_id.is_none()
    {
        let page = request
            .args
            .get("url")
            .and_then(|s| s.as_str())
            .and_then(Page::resolve)
            .unwrap_or(Page::Start);
        let primary = if cx.try_global::<Session>().is_none() {
            start_session(false, parse_render_preference_env(), cx)
        } else {
            None
        };
        open_omasium_window(
            page,
            Vec::new(),
            None,
            false,
            parse_render_preference_env(),
            None,
            WindowMode::Browser,
            primary,
            Completion {
                reply: Some(envelope),
                ..Default::default()
            },
            cx,
        );
        return;
    }
    let action = request.action.as_str();
    if !owner && request.target.tab_id.is_none() {
        request.target.tab_id = request
            .args
            .get("tab_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
    }
    let requested_window = request.target.window_id.as_deref();
    let requested_tab = request
        .target
        .tab_id
        .as_deref()
        .or_else(|| request.args.get("tab_id").and_then(|v| v.as_str()));
    let explicit = requested_window.is_some() || requested_tab.is_some();
    let candidates: Vec<_> = live
        .iter()
        .filter(|(_, s)| {
            let shell = s.read(cx);
            let ctrl = &shell.controller;
            let mode = shell.window_mode;
            if !owner && mode != WindowMode::Browser {
                return false;
            }
            let role_matches = match action {
                "peek.promote" | "peek.close" => mode == WindowMode::Peek,
                "pip.close" => mode == WindowMode::Pip,
                "pip.toggle" => matches!(mode, WindowMode::Browser | WindowMode::Pip),
                "window.list" | "tabs.list" | "tab.list" | "capabilities" => true,
                _ => explicit || mode == WindowMode::Browser,
            };
            role_matches
                && requested_window.is_none_or(|raw| raw == ctrl.window_id().to_string())
                && requested_tab.is_none_or(|raw| {
                    raw.parse::<TabId>()
                        .ok()
                        .and_then(|tid| ctrl.tab(tid))
                        .is_some_and(|t| t.window_id == ctrl.window_id())
                })
        })
        .collect();
    let target = candidates
        .iter()
        .copied()
        .find(|(h, _)| Some(h.window_id()) == focused);
    if target.is_none()
        && candidates.len() > 1
        && matches!(action, "peek.promote" | "peek.close" | "pip.close")
    {
        let _ = envelope.reply_tx.send(ActionResponse::err(
            request,
            ActionStatus::StaleTarget,
            "ambiguous_target",
            "Specify the window ID to select one window",
        ));
        return;
    }
    let Some((handle, entity)) = target.or_else(|| candidates.last().copied()) else {
        let _ = envelope.reply_tx.send(ActionResponse::err(
            request,
            ActionStatus::StaleTarget,
            "window_unavailable",
            "No live window matches the requested target",
        ));
        return;
    };
    if owner && action == "window.focus" {
        let id = entity.read(cx).controller.window_id().to_string();
        let response = match handle.update(cx, |_, window, _| window.activate_window()) {
            Ok(()) => ActionResponse::ok(request, json!({"window_id":id,"focused":true})),
            Err(_) => ActionResponse::err(
                request,
                ActionStatus::StaleTarget,
                "window_unavailable",
                "Window closed before focus",
            ),
        };
        let _ = envelope.reply_tx.send(response);
        return;
    }
    if owner && matches!(action, "window.list" | "tabs.list" | "tab.list") {
        let ctrl = &entity.read(cx).controller;
        let result = if action == "window.list" {
            let windows: Vec<_> = candidates
                .iter()
                .map(|(h, s)| {
                    let shell = s.read(cx);
                    let mut row =
                        shell::broker_bridge::window_summary(&shell.controller, &shell.right_panel);
                    row["app_id"] = json!(
                        shell
                            .app_launch
                            .as_ref()
                            .map_or(shell.window_mode.app_id(), |a| a.id.as_str())
                    );
                    row["focused"] = json!(Some(h.window_id()) == focused);
                    row
                })
                .collect();
            json!({"windows":windows})
        } else {
            let tabs: Vec<_> = candidates
                .iter()
                .flat_map(|(_, s)| shell::broker_bridge::tab_summaries(&s.read(cx).controller))
                .filter(|row| requested_tab.is_none_or(|id| row["tab_id"] == id))
                .collect();
            json!({"tabs":tabs, "window_id":ctrl.window_id().to_string(),
                "active_tab_id":ctrl.active_tab_id().map(|t| t.to_string())})
        };
        let _ = envelope.reply_tx.send(ActionResponse::ok(request, result));
        return;
    }
    let activate = owner && matches!(action, "tab.activate" | "tab.focus" | "window.focus");
    let mut pending = Some(envelope);
    let updated = handle.update(cx, |_, window, cx| {
        if let Some(env) = pending.take() {
            if activate {
                window.activate_window();
            }
            entity.update(cx, |shell, cx| shell.handle_broker_request(env, window, cx));
        }
    });
    if updated.is_err()
        && let Some(env) = pending
    {
        let _ = env.reply_tx.send(ActionResponse::err(
            &env.request,
            ActionStatus::Disconnected,
            "window_unavailable",
            "Window closed before handling request",
        ));
    }
}

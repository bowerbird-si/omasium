//! Resolve live targets at dispatch time, after any pending move or close.
use super::*;
use omasium_protocol::{ActionResponse, ActionStatus};
use serde_json::json;

/// Raise an Omasium window to the desktop foreground without warping the user's
/// physical OS mouse cursor. On Hyprland, uses atomic `cursor:no_warps` batching
/// via IPC instead of `xdg_activation_v1` (`window.activate_window()`), because
/// `xdg_activation_v1` triggers Hyprland's cursor warp when `cursor:no_warps` is
/// false. Falls back to `window.activate_window()` on other compositors.
pub(crate) fn raise_window_to_foreground(window: &mut Window, title_hint: Option<String>) {
    let hypr = omasium_omarchy::HyprlandClient::discover();
    if hypr.is_available() {
        let pid = i64::from(std::process::id());
        let _ = std::thread::Builder::new()
            .name("omasium-window-raise".into())
            .spawn(move || {
                if let Some(hint) = title_hint.as_deref().filter(|s| !s.is_empty())
                    && matches!(
                        hypr.focus_omasium_window_no_warp(
                            &omasium_omarchy::WindowFocusTarget::PidAndTitle {
                                pid,
                                title_contains: Some(hint.to_owned()),
                            }
                        ),
                        Ok(omasium_omarchy::FocusOutcome::Focused { .. })
                    )
                {
                    return;
                }
                let _ = hypr.focus_omasium_window_no_warp(
                    &omasium_omarchy::WindowFocusTarget::PidAndTitle {
                        pid,
                        title_contains: None,
                    },
                );
            });
    } else {
        window.activate_window();
    }
}

// A GPUI browser window owns one core window per visited workspace. Only
// owner discovery and explicit activation may cross that workspace boundary.
fn discoverable(shell: &Shell, id: omasium_core::WindowId) -> bool {
    let ctrl = &shell.controller;
    id == ctrl.window_id()
        || (shell.window_mode == WindowMode::Browser
            && !ctrl.is_private_workspace_active()
            && ctrl.state().window(id).is_some_and(|w| !w.is_private()))
}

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
    let allowed_during_private_step =
        matches!(
            request.action.as_str(),
            "capabilities" | "supervision.status" | "page.origin"
        ) || crate::shell::broker_bridge::is_origin_only_wait_request(request);
    if suspended && !allowed_during_private_step {
        let _ = envelope.reply_tx.send(ActionResponse::err(
            request,
            ActionStatus::Denied,
            "private_step_suspended",
            "Client access is paused during a Private Step",
        ));
        return;
    }
    // A live request must never perform a real action when asked for a preview.
    // Only `organization.apply` implements a safe scratch-clone `--dry-run` preview.
    if request.dry_run && request.action.as_str() != "organization.apply" {
        let _ = envelope.reply_tx.send(ActionResponse::err(
            request,
            ActionStatus::Unsupported,
            "dry_run_unavailable",
            "The live browser cannot preview this request. No action was performed.",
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
                if discoverable(shell, row.window_id)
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
            let title_hint = entity
                .read(cx)
                .controller
                .active_tab()
                .map(|t| t.title.clone());
            let response = match handle.update(cx, |_, w, _| {
                raise_window_to_foreground(w, title_hint);
            }) {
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
                    ..Default::default()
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
            start_session(crate::Startup::Normal, parse_render_preference_env(), cx)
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
    if let Some(raw) = request.args.get("tab_id")
        && (raw.as_str().is_none()
            || request
                .target
                .tab_id
                .as_deref()
                .is_some_and(|id| Some(id) != raw.as_str()))
    {
        let _ = envelope.reply_tx.send(ActionResponse::err(
            request,
            ActionStatus::StaleTarget,
            "invalid_tab_id",
            "Invalid or conflicting tab target",
        ));
        return;
    }
    let requested_window = request.target.window_id.as_deref();
    let requested_tab = request
        .target
        .tab_id
        .as_deref()
        .or_else(|| request.args.get("tab_id").and_then(|v| v.as_str()));
    let requested_tab = requested_tab.or_else(|| {
        (action == "tab.split")
            .then(|| request.args.get("primary_tab_id")?.as_str())
            .flatten()
    });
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
                "window.list" | "tabs.list" | "tab.list" | "capabilities" | "shell.ui_tree" => true,
                _ => explicit || mode == WindowMode::Browser,
            };
            let org_action = matches!(
                action,
                "organization.snapshot"
                    | "organization.apply"
                    | "organization.undo"
                    | "folder.create"
                    | "folder.rename"
                    | "folder.move"
                    | "folder.reorder"
                    | "folder.toggle"
                    | "tab.move"
                    | "tab.reorder"
                    | "tab.list"
                    | "tabs.list"
            );
            let cross_workspace = (owner
                && (matches!(action, "tab.list" | "tabs.list")
                    || (requested_tab.is_some()
                        && matches!(action, "tab.activate" | "tab.focus"))))
                || org_action;
            let matches_window = |id: omasium_core::WindowId| {
                requested_window.is_none_or(|raw| raw == id.to_string())
                    && (id == ctrl.window_id() || (cross_workspace && discoverable(shell, id)))
            };
            role_matches
                && if let Some(raw) = requested_tab {
                    raw.parse::<TabId>()
                        .ok()
                        .and_then(|tid| ctrl.tab(tid))
                        .is_some_and(|t| matches_window(t.window_id))
                } else if requested_window.is_some() && cross_workspace {
                    ctrl.state()
                        .windows()
                        .into_iter()
                        .any(|w| matches_window(w.id))
                } else {
                    matches_window(ctrl.window_id())
                }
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
    if owner
        && !is_live_automation_action(action)
        && let Some(expected) = request.target.document_id
    {
        let shell = entity.read(cx);
        let ctrl = &shell.controller;
        let tab = requested_tab.map_or_else(|| ctrl.active_tab_id(), |id| id.parse().ok());
        let revision = tab
            .and_then(|id| ctrl.tab(id)?.view_id)
            .map(|view| shell.views.get(&view).map_or(1, |v| v.document_id().max(1)));
        if revision != Some(expected) {
            let _ = envelope.reply_tx.send(ActionResponse::err(
                request,
                ActionStatus::StaleTarget,
                "stale_document",
                "The requested document is no longer current",
            ));
            return;
        }
    }
    if owner && action == "window.focus" {
        let id = entity.read(cx).controller.window_id().to_string();
        let title_hint = entity
            .read(cx)
            .controller
            .active_tab()
            .map(|t| t.title.clone());
        let response = match handle.update(cx, |_, window, _| {
            raise_window_to_foreground(window, title_hint);
        }) {
            Ok(()) => ActionResponse::ok(
                request,
                json!({"window_id":id,"focused":true,"window_raised":true}),
            ),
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
            let mut tabs = Vec::new();
            for (_, entry) in &candidates {
                let shell = entry.read(cx);
                let controller = &shell.controller;
                for w in controller.state().windows() {
                    if discoverable(shell, w.id)
                        && requested_window.is_none_or(|id| id == w.id.to_string())
                    {
                        tabs.extend(
                            shell::broker_bridge::workspace_tabs(controller, w.id)
                                .into_iter()
                                .filter(|row| requested_tab.is_none_or(|id| row["tab_id"] == id)),
                        );
                    }
                }
            }
            let window_id =
                requested_window.map_or_else(|| ctrl.window_id().to_string(), str::to_owned);
            let active = ctrl
                .active_tab_id()
                .filter(|_| window_id == ctrl.window_id().to_string());
            json!({"tabs":tabs, "window_id":window_id,"active_tab_id":active.map(|t| t.to_string())})
        };
        let _ = envelope.reply_tx.send(ActionResponse::ok(request, result));
        return;
    }
    let switch_workspace = owner && matches!(action, "tab.activate" | "tab.focus" | "window.focus");
    let switch_to = if switch_workspace {
        let ctrl = &entity.read(cx).controller;
        requested_tab
            .and_then(|id| id.parse::<TabId>().ok())
            .and_then(|id| ctrl.tab(id))
            .map(|t| t.window_id)
            .filter(|id| *id != ctrl.window_id())
    } else {
        None
    };
    let mut pending = Some(envelope);
    let updated = handle.update(cx, |_, window, cx| {
        if let Some(env) = pending.take() {
            entity.update(cx, |shell, cx| {
                if let Some(id) = switch_to {
                    let ctrl = &shell.controller;
                    let index = ctrl
                        .state()
                        .window(id)
                        .and_then(|w| {
                            ctrl.workspace_items()
                                .into_iter()
                                .find(|item| item.workspace_id == w.workspace_id)
                        })
                        .map(|item| item.index);
                    if let Some(index) = index {
                        shell.switch_workspace(index, window, cx);
                    }
                    if shell.controller.window_id() != id {
                        let _ = env.reply_tx.send(ActionResponse::err(
                            &env.request,
                            ActionStatus::StaleTarget,
                            "workspace_unavailable",
                            "The workspace could not be activated",
                        ));
                        return;
                    }
                }
                shell.handle_broker_request(env, window, cx);
            });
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

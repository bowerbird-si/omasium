//! Phase 5.3 Omarchy Desktop & Routing Bridge (`BWB-1534`, `BWB-1680`, `BWB-1688`).
//!
//! - Wires `omasium-omarchy::MprisController` and best-effort session D-Bus
//!   `MprisDbusService` (`org.mpris.MediaPlayer2.omasium`) so live
//!   `AudioStateChanged` events publish MPRIS metadata with strict Private-tab
//!   masking (`PRIVATE_PLAYBACK_TITLE`) and zero zombie bus names on shutdown.
//! - Wires `omasium-routing::RoutingEngine` + `omasium-omarchy::HyprlandClient`
//!   for the deterministic 4-stage external URL pipeline (URL hygiene -> OAuth
//!   Callback Guard -> Lua/`routing.toml` -> exact-URL reuse -> `on_ambiguous`),
//!   enriching `source_app` from Hyprland when available and degrading cleanly
//!   when running outside Hyprland (e.g. headless CI / Sway).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use omasium_config::{ExternalLinkFocus, MediaConfig, OmasiumConfig};
use omasium_core::{BrowserState, CoreError, Tab, TabId};
use omasium_engine::ViewId;
use omasium_omarchy::{
    HyprlandClient, HyprlandTransport, MediaPlaybackStatus, MediaTabState, MprisCommand,
    MprisController, MprisDbusService, PRIVATE_PLAYBACK_TITLE,
};
use omasium_routing::{
    CrossProfileToast, ExternalLinkRequest, RouteDecision, RouteExplanation, RoutingContext,
    RoutingEngine, RoutingError, RoutingTomlStore, StoredRoutingRule,
};

use super::cef_engine::{EngineEffect, Page, ShellController, ViewAudioState};
use super::origin::{canonical_url, tab_display_label};

/// Environment variable disabling session D-Bus MPRIS registration (useful in
/// isolated test harnesses). In-process [`MprisController`] state remains active.
pub const DISABLE_MPRIS_ENV: &str = "OMASIUM_DISABLE_MPRIS";

// ============================================================================
// MPRIS2 Controller & Best-Effort Session D-Bus Lifecycle (`BWB-1688`)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MprisSignal {
    Sync,
    Shutdown,
}

/// Build a privacy-safe [`MediaTabState`] for `tab` and its live [`ViewAudioState`].
///
/// Strict privacy invariant (`docs/downloads-media.md` §2.2):
/// Private tabs NEVER pass their real title, URL, artist, album, or artwork
/// into [`MprisController`] — their title is unconditionally masked to
/// [`PRIVATE_PLAYBACK_TITLE`] and all identifying URLs/metadata are stripped.
#[must_use]
pub fn build_mpris_tab_state(tab: &Tab, audio: ViewAudioState) -> MediaTabState {
    let status = if audio.audible {
        MediaPlaybackStatus::Playing
    } else {
        MediaPlaybackStatus::Stopped
    };
    if tab.is_private {
        return MediaTabState::new(tab.id, true, status, PRIVATE_PLAYBACK_TITLE);
    }
    let title = tab_display_label(&tab.title, &tab.current_url);
    let mut state = MediaTabState::new(tab.id, false, status, title);
    let cleaned = canonical_url(&tab.current_url);
    if cleaned.starts_with("http://") || cleaned.starts_with("https://") {
        state.url = Some(cleaned);
    }
    state
}

/// Update `mpris` from `controller`'s live tab + audio state for `view_id`.
///
/// Returns `true` if a tab bound to `view_id` was found and synced.
pub fn sync_mpris_for_view(
    mpris: &MprisController,
    controller: &ShellController,
    view_id: ViewId,
) -> bool {
    let Some(tab) = controller.state().tab_by_view(view_id) else {
        return false;
    };
    let audio = controller.view_audio_state(view_id);
    mpris.update_tab(build_mpris_tab_state(tab, audio));
    true
}

/// Live MPRIS2 bridge managing [`MprisController`] and an optional best-effort
/// session D-Bus [`MprisDbusService`] task.
pub struct MprisBridge {
    controller: Arc<MprisController>,
    signal_tx: Option<async_channel::Sender<MprisSignal>>,
    command_rx: Option<async_channel::Receiver<MprisCommand>>,
    done_rx: Option<async_channel::Receiver<()>>,
}

impl MprisBridge {
    /// Start an in-process [`MprisController`] and best-effort session D-Bus
    /// [`MprisDbusService`] on `executor` when D-Bus is present and enabled.
    ///
    /// Fails silently/gracefully when `DBUS_SESSION_BUS_ADDRESS` is absent,
    /// `OMASIUM_DISABLE_MPRIS=1` is set, or the session bus declines registration.
    #[must_use]
    pub fn start(config: MediaConfig, executor: Option<&gpui::BackgroundExecutor>) -> Self {
        let (cmd_tx, cmd_rx) = async_channel::bounded(32);
        let controller = Arc::new(MprisController::with_command_channel(
            config.clone(),
            cmd_tx,
        ));

        let disabled_env = std::env::var(DISABLE_MPRIS_ENV)
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let has_dbus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty());

        if disabled_env || !config.mpris || !has_dbus {
            return Self {
                controller,
                signal_tx: None,
                command_rx: Some(cmd_rx),
                done_rx: None,
            };
        }

        let Some(bg) = executor else {
            return Self {
                controller,
                signal_tx: None,
                command_rx: Some(cmd_rx),
                done_rx: None,
            };
        };

        let (signal_tx, signal_rx) = async_channel::bounded::<MprisSignal>(16);
        let (done_tx, done_rx) = async_channel::bounded::<()>(1);
        let svc_ctrl = Arc::clone(&controller);

        bg.spawn(async move {
            match MprisDbusService::start(svc_ctrl).await {
                Ok(service) => {
                    while let Ok(sig) = signal_rx.recv().await {
                        match sig {
                            MprisSignal::Sync => {
                                let _ = service.notify_properties_changed().await;
                            }
                            MprisSignal::Shutdown => {
                                let _ = service.shutdown().await;
                                break;
                            }
                        }
                    }
                    // If `signal_tx` was dropped without explicit `Shutdown`, `service`
                    // drops here and releases the D-Bus connection cleanly.
                }
                Err(_) => {
                    // Gracefully stay silent in headless CI / Sway / missing D-Bus setups.
                }
            }
            let _ = done_tx.try_send(());
        })
        .detach();

        Self {
            controller,
            signal_tx: Some(signal_tx),
            command_rx: Some(cmd_rx),
            done_rx: Some(done_rx),
        }
    }

    #[must_use]
    pub fn controller(&self) -> &Arc<MprisController> {
        &self.controller
    }

    /// Take the inbound [`MprisCommand`] receiver so the GPUI foreground window
    /// can handle hardware media key commands (`PlayPause`, `Stop`, `Raise`, etc.).
    pub fn take_command_rx(&mut self) -> Option<async_channel::Receiver<MprisCommand>> {
        self.command_rx.take()
    }

    pub fn update_config(&self, config: MediaConfig) {
        self.controller.set_config(config);
        self.notify_changed();
    }

    pub fn sync_view(&self, controller: &ShellController, view_id: ViewId) {
        if sync_mpris_for_view(&self.controller, controller, view_id) {
            self.notify_changed();
        }
    }

    pub fn remove_tab(&self, tab_id: TabId) {
        if self.controller.remove_tab(tab_id) {
            self.notify_changed();
        }
    }

    pub fn clear_all(&self) {
        self.controller.clear_all();
        self.notify_changed();
    }

    pub fn notify_changed(&self) {
        if let Some(tx) = &self.signal_tx {
            let _ = tx.try_send(MprisSignal::Sync);
        }
    }

    /// Trigger clean zero-zombie MPRIS teardown, returning an async handle that
    /// waits briefly for `MprisDbusService::shutdown` to release the bus name.
    pub fn begin_shutdown(&mut self) -> Option<async_channel::Receiver<()>> {
        self.controller.clear_all();
        if let Some(tx) = self.signal_tx.take() {
            let _ = tx.try_send(MprisSignal::Shutdown);
        }
        self.done_rx.take()
    }
}

impl Drop for MprisBridge {
    fn drop(&mut self) {
        self.controller.clear_all();
        if let Some(tx) = self.signal_tx.take() {
            let _ = tx.try_send(MprisSignal::Shutdown);
        }
    }
}

/// Bounded wait helper used in GPUI `on_app_quit` so MPRIS D-Bus teardown releases
/// `org.mpris.MediaPlayer2.omasium` cleanly without ever stalling process exit.
pub async fn await_mpris_shutdown(
    done_rx: Option<async_channel::Receiver<()>>,
    executor: gpui::BackgroundExecutor,
) {
    let Some(rx) = done_rx else {
        return;
    };
    let timer = executor.timer(Duration::from_millis(250));
    let recv = rx.recv();
    futures_race_two(recv, timer).await;
}

async fn futures_race_two<A, B>(a: A, b: B)
where
    A: std::future::Future,
    B: std::future::Future,
{
    use std::pin::pin;
    use std::task::Poll;

    let mut a = pin!(a);
    let mut b = pin!(b);
    std::future::poll_fn(|cx| {
        if a.as_mut().poll(cx).is_ready() || b.as_mut().poll(cx).is_ready() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

// ============================================================================
// 4-Stage External Link Routing & Hyprland `source_app` Enrichment (`BWB-1680`)
// ============================================================================

/// Default path for user-created 1-click routing rules (`~/.config/omasium/routing.toml`).
#[must_use]
pub fn routing_toml_path(config_dir: &Path) -> PathBuf {
    config_dir.join("routing.toml")
}

/// Build a [`RoutingEngine`] merging validated `config.lua` rules (top precedence)
/// with any persisted `routing.toml` rules.
#[must_use]
pub fn build_routing_engine(config: &OmasiumConfig, config_dir: &Path) -> RoutingEngine {
    let store = RoutingTomlStore::new(routing_toml_path(config_dir));
    RoutingEngine::from_config_and_store(config.clone(), &store)
        .unwrap_or_else(|_| RoutingEngine::new(config.clone(), Vec::new()))
}

/// Run the full 4-stage external URL routing pipeline enriched with Hyprland's
/// active window class (`source_app`) via any [`HyprlandTransport`] (real Unix
/// socket in production, mock transport in headless tests).
pub fn evaluate_external_url_with_hyprland<T: HyprlandTransport>(
    raw_url: &str,
    focus_override: Option<ExternalLinkFocus>,
    config: &OmasiumConfig,
    toml_rules: &[StoredRoutingRule],
    state: &BrowserState,
    hyprland: &HyprlandClient<T>,
) -> Result<RouteExplanation, RoutingError> {
    let mut req = ExternalLinkRequest::new(raw_url);
    if let Some(focus) = focus_override {
        req = req.with_focus_override(focus);
    }
    let req = hyprland.enrich_external_link_request(req);
    let ctx = RoutingContext::from_browser_state(state);
    let engine = RoutingEngine::new(config.clone(), toml_rules.to_vec());
    engine.evaluate_external_link(&req, &ctx)
}

/// Live production entrypoint: loads `routing.toml`, discovers Hyprland if
/// running (degrading cleanly to `source_app = None` otherwise), and runs the
/// 4-stage [`RoutingEngine`] against `state`.
pub fn evaluate_external_url_live(
    raw_url: &str,
    focus_override: Option<ExternalLinkFocus>,
    config: &OmasiumConfig,
    config_dir: &Path,
    state: &BrowserState,
) -> Result<RouteExplanation, RoutingError> {
    let store = RoutingTomlStore::new(routing_toml_path(config_dir));
    let toml_rules = store.load_rules().unwrap_or_default();
    let hyprland = HyprlandClient::discover();
    evaluate_external_url_with_hyprland(
        raw_url,
        focus_override,
        config,
        &toml_rules,
        state,
        &hyprland,
    )
}

/// Run Stage 1 hygiene + 4-stage routing on a CLI-supplied external `http(s)://`
/// URL before initial window creation (preserving `omasium://` internal URLs verbatim).
#[must_use]
pub fn resolve_cli_launch_url(
    raw_url: &str,
    config: &OmasiumConfig,
    config_dir: &Path,
) -> Option<RouteExplanation> {
    let trimmed = raw_url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return None;
    }
    let engine = build_routing_engine(config, config_dir);
    let hyprland = HyprlandClient::discover();
    let req = hyprland.enrich_external_link_request(ExternalLinkRequest::new(trimmed));
    let ctx = RoutingContext {
        active_profile_hint: Some(config.browsing.default_profile.clone()),
        ..RoutingContext::default()
    };
    engine.evaluate_external_link(&req, &ctx).ok()
}

/// Extract the final cleaned destination URL from any [`RouteDecision`].
#[must_use]
pub fn decision_url(decision: &RouteDecision) -> &str {
    match decision {
        RouteDecision::OAuthActiveProfile { url, .. }
        | RouteDecision::OAuthAskProfile { url, .. }
        | RouteDecision::ReuseTab { url, .. }
        | RouteDecision::OpenTab { url, .. }
        | RouteDecision::AskDestination { url, .. } => url.as_str(),
    }
}

/// Outcome of applying a [`RouteExplanation`] to a live [`ShellController`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedRouteOutcome {
    pub tab_id: Option<TabId>,
    pub reused_existing: bool,
    pub cleaned_url: String,
    pub toast: Option<String>,
    pub cross_profile_toast: Option<CrossProfileToast>,
    pub needs_ambiguous_choice: bool,
}

/// Apply a [`RouteExplanation`] from [`RoutingEngine`] to `controller`, reusing
/// an existing clean tab when `ReuseTab` fired or opening a normal tab for
/// `OpenTab` / `OAuthActiveProfile` (never hijacking Private windows or
/// auto-launching Little Omasium).
pub fn apply_route_explanation(
    controller: &mut ShellController,
    explanation: &RouteExplanation,
) -> Result<(AppliedRouteOutcome, Vec<EngineEffect>), CoreError> {
    let toast_from_cross = explanation
        .cross_profile_toast
        .as_ref()
        .map(|t| format!("{} [{}]", t.message, t.undo_label));

    match &explanation.decision {
        RouteDecision::ReuseTab {
            tab_id,
            url,
            focus,
            workspace,
            ..
        } => {
            let effects = if *focus != ExternalLinkFocus::Background {
                controller.activate_tab(*tab_id)?
            } else {
                Vec::new()
            };
            let toast = toast_from_cross.or_else(|| {
                if *focus == ExternalLinkFocus::Background {
                    Some(format!(
                        "Reused tab in {}",
                        workspace.as_deref().unwrap_or("active window")
                    ))
                } else {
                    None
                }
            });
            Ok((
                AppliedRouteOutcome {
                    tab_id: Some(*tab_id),
                    reused_existing: true,
                    cleaned_url: url.clone(),
                    toast,
                    cross_profile_toast: explanation.cross_profile_toast.clone(),
                    needs_ambiguous_choice: false,
                },
                effects,
            ))
        }
        RouteDecision::OAuthActiveProfile {
            url,
            focus,
            workspace,
            profile,
            ..
        }
        | RouteDecision::OpenTab {
            url,
            focus,
            workspace,
            profile,
            ..
        } => {
            let mut effects = Vec::new();
            let switched_workspace = workspace.as_deref().and_then(|ws| {
                let fx = controller.activate_workspace_by_name(ws)?;
                effects.extend(fx);
                Some(ws.to_owned())
            });
            let profile_override = (!profile.trim().is_empty()
                && !profile.eq_ignore_ascii_case("Main"))
            .then(|| {
                controller
                    .profiles()
                    .into_iter()
                    .find(|p| p.name.eq_ignore_ascii_case(profile))
                    .map(|p| p.id)
                    .or_else(|| controller.create_profile(profile).ok())
            })
            .flatten();
            let activate = *focus != ExternalLinkFocus::Background;
            let page = Page::from_stored_url(url);
            let (tab_id, open_fx) =
                controller.open_new_tab_in_profile(page, None, profile_override, activate)?;
            effects.extend(open_fx);
            let toast = toast_from_cross.or_else(|| {
                if !activate {
                    Some(format!(
                        "Opened in {}",
                        switched_workspace
                            .as_deref()
                            .or(workspace.as_deref())
                            .unwrap_or("background")
                    ))
                } else {
                    switched_workspace.map(|ws| format!("Routed to workspace {ws}"))
                }
            });
            Ok((
                AppliedRouteOutcome {
                    tab_id: Some(tab_id),
                    reused_existing: false,
                    cleaned_url: url.clone(),
                    toast,
                    cross_profile_toast: explanation.cross_profile_toast.clone(),
                    needs_ambiguous_choice: false,
                },
                effects,
            ))
        }
        RouteDecision::OAuthAskProfile { url, reason, .. }
        | RouteDecision::AskDestination { url, reason, .. } => {
            let page = Page::from_stored_url(url);
            let (tab_id, effects) = controller.open_new_tab(page, None, true)?;
            Ok((
                AppliedRouteOutcome {
                    tab_id: Some(tab_id),
                    reused_existing: false,
                    cleaned_url: url.clone(),
                    toast: Some(format!(
                        "Ambiguous route ({reason}) · opened in active window"
                    )),
                    cross_profile_toast: explanation.cross_profile_toast.clone(),
                    needs_ambiguous_choice: true,
                },
                effects,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::host_protocol::HelperExtensionEvent;
    use omasium::Route;
    use omasium_config::{MprisPrivateMode, RoutingRuleConfig};
    use omasium_omarchy::MockHyprlandTransport;

    #[test]
    fn routing_engine_4_stage_pipeline_with_hyprland_source_app_oauth_and_reuse() {
        let mut cfg = OmasiumConfig::default();
        cfg.routing.rules.push(RoutingRuleConfig {
            host: Some("github.com".into()),
            path: None,
            source_app: Some("slack".into()),
            scheme: None,
            workspace: "Work".into(),
            profile: Some("work".into()),
            focus: Some(ExternalLinkFocus::Activate),
        });

        let (mut ctrl, _) = ShellController::new_with_initial_page(
            Page::Web(Route::Web("https://github.com/omarchy/omasium".into())),
            None,
        );

        // Stage 1 (UTM hygiene) + Stage 3 (Hyprland active window class "slack" -> rule match).
        let transport = MockHyprlandTransport::new();
        transport.push_response(
            "j/activewindow",
            r#"{"address":"0x1","class":"slack","title":"Slack","workspace":{"id":2,"name":"2"}}"#,
        );
        let hypr = HyprlandClient::new(transport);

        let expl = evaluate_external_url_with_hyprland(
            "https://github.com/omarchy/omasium/issues/1?utm_source=slack&fbclid=xyz",
            None,
            &cfg,
            &[],
            ctrl.state(),
            &hypr,
        )
        .unwrap();
        assert_eq!(
            decision_url(&expl.decision),
            "https://github.com/omarchy/omasium/issues/1",
            "Stage 1 must strip tracking query parameters"
        );
        assert!(matches!(
            &expl.decision,
            RouteDecision::OpenTab { profile, workspace, .. }
            if profile == "work" && workspace.as_deref() == Some("Work")
        ));

        // Stage 2: OAuth Callback Guard overrides routing rules so SSO stays in active profile.
        let oauth_expl = evaluate_external_url_with_hyprland(
            "https://github.com/login/oauth/authorize?client_id=abc&redirect_uri=https://app.example/cb&state=xyz",
            None,
            &cfg,
            &[],
            ctrl.state(),
            &hypr,
        )
        .unwrap();
        assert!(matches!(
            oauth_expl.decision,
            RouteDecision::OAuthActiveProfile { .. } | RouteDecision::OAuthAskProfile { .. }
        ));

        // Stage 4: Exact-URL reuse finds the already-open tab and focuses it without duplicating.
        let existing_tab = ctrl.active_tab_id().unwrap();
        let (_tab2, _) = ctrl
            .open_new_tab(Page::Web(Route::Journal), None, true)
            .unwrap();
        let reuse_cfg = OmasiumConfig::default();
        let no_hypr = HyprlandClient::new(MockHyprlandTransport::unavailable());
        let reuse_expl = evaluate_external_url_with_hyprland(
            "https://github.com/omarchy/omasium",
            None,
            &reuse_cfg,
            &[],
            ctrl.state(),
            &no_hypr,
        )
        .unwrap();
        let (applied, _fx) = apply_route_explanation(&mut ctrl, &reuse_expl).unwrap();
        assert!(applied.reused_existing);
        assert_eq!(applied.tab_id, Some(existing_tab));
        assert_eq!(ctrl.active_tab_id(), Some(existing_tab));
        assert_eq!(
            ctrl.tab_count(),
            2,
            "must reuse tab rather than opening a 3rd"
        );
    }

    #[test]
    fn mpris_controller_masks_private_tab_titles_and_clears_without_zombie_state() {
        // 1. Ordinary tab exposes real title & canonical URL.
        let (mut ctrl, _) = ShellController::new_with_initial_page(
            Page::Web(Route::Web("https://music.example.com/track/42".into())),
            None,
        );
        let vid = ctrl.active_view_id().unwrap();
        ctrl.on_cef_committed(
            vid,
            1,
            &Route::Web("https://music.example.com/track/42".into()),
        );
        ctrl.on_cef_title(vid, 1, "Ambient Synth Wave");
        ctrl.on_helper_extension_event(HelperExtensionEvent::AudioStateChanged {
            view_id: vid.raw(),
            audible: true,
            muted: false,
            has_video_access: false,
            has_audio_access: false,
        });

        let mpris = MprisController::new(MediaConfig {
            mpris: true,
            mpris_private: MprisPrivateMode::Generic,
            ..MediaConfig::default()
        });
        assert!(sync_mpris_for_view(&mpris, &ctrl, vid));
        let snap = mpris.snapshot();
        assert_eq!(snap.playback_status, MediaPlaybackStatus::Playing);
        assert_eq!(snap.metadata.title.as_deref(), Some("Ambient Synth Wave"));
        assert_eq!(
            snap.metadata.url.as_deref(),
            Some("https://music.example.com/track/42")
        );

        // 2. Private tab MUST mask its title as PRIVATE_PLAYBACK_TITLE & strip URL in Generic mode.
        let (mut priv_ctrl, _) = ShellController::new_private_with_initial_page(Page::Web(
            Route::Web("https://secret-audio.example/private-session".into()),
        ));
        let pvid = priv_ctrl.active_view_id().unwrap();
        priv_ctrl.on_cef_committed(
            pvid,
            1,
            &Route::Web("https://secret-audio.example/private-session".into()),
        );
        priv_ctrl.on_cef_title(pvid, 1, "Top Secret Medical Lecture");
        assert_eq!(
            priv_ctrl.active_tab().unwrap().title,
            "Top Secret Medical Lecture"
        );
        priv_ctrl.on_helper_extension_event(HelperExtensionEvent::AudioStateChanged {
            view_id: pvid.raw(),
            audible: true,
            muted: false,
            has_video_access: false,
            has_audio_access: false,
        });
        let priv_mpris = MprisController::new(MediaConfig {
            mpris: true,
            mpris_private: MprisPrivateMode::Generic,
            ..MediaConfig::default()
        });
        assert!(sync_mpris_for_view(&priv_mpris, &priv_ctrl, pvid));
        let psnap = priv_mpris.snapshot();
        assert_eq!(psnap.playback_status, MediaPlaybackStatus::Playing);
        assert_eq!(
            psnap.metadata.title.as_deref(),
            Some(PRIVATE_PLAYBACK_TITLE)
        );
        assert!(psnap.metadata.url.is_none());

        // 3. In `Hide` mode, Private playback is hidden completely from MPRIS.
        priv_mpris.set_config(MediaConfig {
            mpris: true,
            mpris_private: MprisPrivateMode::Hide,
            ..MediaConfig::default()
        });
        let hidden_snap = priv_mpris.snapshot();
        assert_eq!(hidden_snap.playback_status, MediaPlaybackStatus::Stopped);
        assert!(hidden_snap.metadata.title.is_none());

        // 4. Clearing / removing tabs leaves zero stale playback state.
        mpris.clear_all();
        let cleared = mpris.snapshot();
        assert_eq!(cleared.playback_status, MediaPlaybackStatus::Stopped);
        assert!(cleared.metadata.title.is_none());
    }

    #[test]
    fn apply_route_explanation_switches_workspace_and_profile_when_routed() {
        let mut cfg = OmasiumConfig::default();
        cfg.routing.rules.push(RoutingRuleConfig {
            host: Some("github.com".into()),
            path: None,
            source_app: Some("slack".into()),
            scheme: None,
            workspace: "Work".into(),
            profile: Some("Engineering".into()),
            focus: Some(ExternalLinkFocus::Activate),
        });

        let (mut ctrl, _) = ShellController::new_with_initial_page(Page::Start, None);
        let _ = ctrl.create_and_activate_workspace("Work");
        let _ = ctrl.switch_to_workspace_index(0);
        assert_eq!(ctrl.workspace_chip_label(), "Main");

        let transport = MockHyprlandTransport::new();
        transport.push_response(
            "j/activewindow",
            r#"{"address":"0x1","class":"slack","title":"Slack","workspace":{"id":2,"name":"2"}}"#,
        );
        let hypr = HyprlandClient::new(transport);
        let explanation = evaluate_external_url_with_hyprland(
            "https://github.com/bowerbird-si/omasium?utm_source=slack",
            None,
            &cfg,
            &[],
            ctrl.state(),
            &hypr,
        )
        .unwrap();
        let (applied, _fx) = apply_route_explanation(&mut ctrl, &explanation).unwrap();
        assert!(applied.tab_id.is_some());
        assert_eq!(ctrl.workspace_chip_label(), "Work");
        assert_eq!(ctrl.active_profile_name(), "Engineering");
        assert_eq!(
            ctrl.active_tab().unwrap().current_url,
            "https://github.com/bowerbird-si/omasium"
        );
    }
}

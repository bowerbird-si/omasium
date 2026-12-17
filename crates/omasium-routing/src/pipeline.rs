//! 4-Stage External Link (`xdg-open`) Pipeline, Exact-URL Deduplication,
//! Multi-Profile Chooser, 2 s Cross-Profile Toast, Non-Hijacking Internal Hints,
//! and Structured JSON `RouteExplanation` (`omasium route test`)
//! (`BWB-1680`–`BWB-1684`, `docs/routing-peek.md`).

use crate::error::RoutingError;
use crate::hygiene::{HygieneResult, run_stage1_hygiene};
use crate::matcher::{
    EffectiveRule, MatchTarget, MatchedRuleInfo, evaluate_first_match, merge_rules_by_precedence,
};
use crate::oauth::{OAuthTriggerKind, detect_oauth_handshake};
use crate::toml_store::{RoutingTomlStore, StoredRoutingRule};
use omasium_config::{
    ExternalLinkFocus, OmasiumConfig, RoutingAmbiguousPolicy, RoutingInternalPolicy,
};
use omasium_core::{BrowserState, TabId, WindowId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Default duration of the undoable cross-profile route toast (2 seconds per `docs/routing-peek.md` §4).
pub const CROSS_PROFILE_TOAST_DURATION_MS: u64 = 2_000;

/// Incoming external link click (`xdg-open <url>` or `omasium open <url>`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalLinkRequest {
    pub url: String,
    /// Optional active Hyprland caller window class (e.g. `"slack"`, `"t3-code"`, `"ghostty"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    /// Optional explicit focus override (e.g. `omasium open <url> --background`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_override: Option<ExternalLinkFocus>,
}

impl ExternalLinkRequest {
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            source_app: None,
            focus_override: None,
        }
    }

    #[must_use]
    pub fn with_source_app(mut self, source_app: impl Into<String>) -> Self {
        self.source_app = Some(source_app.into());
        self
    }

    #[must_use]
    pub const fn with_focus_override(mut self, focus: ExternalLinkFocus) -> Self {
        self.focus_override = Some(focus);
        self
    }
}

/// Snapshot of an open browser window inspected by Stages 2 & 4.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenWindowInfo {
    pub window_id: WindowId,
    pub profile_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_name: Option<String>,
    pub is_private: bool,
    pub is_focused: bool,
    /// Recency rank where `0` is the most recently focused window.
    pub recency_rank: usize,
}

/// Snapshot of an open browser tab inspected by Stage 4 exact-URL deduplication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTabInfo {
    pub tab_id: TabId,
    pub window_id: WindowId,
    pub profile_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_name: Option<String>,
    pub url: String,
    pub is_private: bool,
    pub has_unsaved_draft: bool,
    pub has_active_cli_watch: bool,
}

/// Runtime snapshot of open windows, tabs, and profiles fed into the routing pipeline.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingContext {
    pub windows: Vec<OpenWindowInfo>,
    pub tabs: Vec<OpenTabInfo>,
    /// Optional fallback active human profile name when no open window is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_profile_hint: Option<String>,
    /// Optional fallback active workspace name when no open window is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_workspace_hint: Option<String>,
    /// Optional explicit OAuth profile binding (e.g. active session/host owner)
    /// that disambiguates Stage 2 when multiple human profiles are open simultaneously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_profile_hint: Option<String>,
}

impl RoutingContext {
    /// Build a [`RoutingContext`] directly from a live [`BrowserState`].
    #[must_use]
    pub fn from_browser_state(state: &BrowserState) -> Self {
        let focused_id = state.focused_window_id();
        let default_prof_name = state
            .profile(state.default_profile_id())
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Main".to_owned());

        // Order windows with focused window first (rank 0), then remaining in order.
        let mut raw_windows = state.windows();
        raw_windows.sort_by_key(|w| usize::from(Some(w.id) != focused_id));

        let mut windows = Vec::with_capacity(raw_windows.len());
        let mut tabs = Vec::new();

        for (recency_rank, win) in raw_windows.into_iter().enumerate() {
            let workspace_name = win
                .workspace_id
                .and_then(|ws_id| state.workspace(ws_id))
                .map(|ws| ws.name.clone());

            let profile_name = if win.is_private() {
                "Private".to_owned()
            } else if let Some(ws_id) = win.workspace_id {
                state
                    .effective_workspace_profile(ws_id)
                    .ok()
                    .and_then(|pid| state.profile(pid))
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| default_prof_name.clone())
            } else if let Some(ftab) = win.focused_tab().and_then(|tid| state.tab(tid)) {
                state
                    .profile(ftab.profile_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| default_prof_name.clone())
            } else {
                default_prof_name.clone()
            };

            windows.push(OpenWindowInfo {
                window_id: win.id,
                profile_name: profile_name.clone(),
                workspace_name: workspace_name.clone(),
                is_private: win.is_private(),
                is_focused: Some(win.id) == focused_id,
                recency_rank,
            });

            for &tab_id in &win.tabs {
                let Some(tab) = state.tab(tab_id) else {
                    continue;
                };
                let tab_profile = if tab.is_private {
                    "Private".to_owned()
                } else {
                    state
                        .profile(tab.profile_id)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| profile_name.clone())
                };
                let has_unsaved_draft =
                    tab.lifecycle.active_draft || tab.lifecycle.before_unload_protected;
                let has_active_cli_watch = !tab.lifecycle.active_loans.is_empty()
                    || !tab.lifecycle.active_grants.is_empty();

                tabs.push(OpenTabInfo {
                    tab_id: tab.id,
                    window_id: win.id,
                    profile_name: tab_profile,
                    workspace_name: workspace_name.clone(),
                    url: tab.current_url.clone(),
                    is_private: tab.is_private || win.is_private(),
                    has_unsaved_draft,
                    has_active_cli_watch,
                });
            }
        }

        Self {
            windows,
            tabs,
            active_profile_hint: None,
            active_workspace_hint: None,
            oauth_profile_hint: None,
        }
    }

    /// Return all non-private open human windows sorted by recency (`focused` first, then `recency_rank`).
    #[must_use]
    pub fn human_windows_by_recency(&self) -> Vec<&OpenWindowInfo> {
        let mut wins: Vec<&OpenWindowInfo> =
            self.windows.iter().filter(|w| !w.is_private).collect();
        wins.sort_by_key(|w| (usize::from(!w.is_focused), w.recency_rank));
        wins
    }

    /// Return distinct non-private open profile names in recency order.
    #[must_use]
    pub fn distinct_open_human_profiles(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut ordered = Vec::new();
        for w in self.human_windows_by_recency() {
            if seen.insert(w.profile_name.clone()) {
                ordered.push(w.profile_name.clone());
            }
        }
        ordered
    }
}

/// Candidate row presented in the 1-key Stage 2 OAuth Account Picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileChooserCandidate {
    pub shortcut_key: char,
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<WindowId>,
}

/// Candidate row presented in the 1-key Stage 4 multi-profile destination picker
/// (`on_ambiguous = "ask"`: `1: shell (Main) · 2: ginger (Studio) · P: Peek`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestinationCandidate {
    pub shortcut_key: char,
    pub window_id: WindowId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub profile: String,
    pub label: String,
}

/// Brief 2-second undoable toast emitted whenever a routing rule switches across
/// profiles (`Main` -> `Studio`), eliminating silent account switches (`docs/routing-peek.md` §4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossProfileToast {
    pub from_profile: String,
    pub to_profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_workspace: Option<String>,
    pub duration_ms: u64,
    pub message: String,
    pub undo_label: String,
}

impl CrossProfileToast {
    #[must_use]
    pub fn new(
        from_profile: impl Into<String>,
        to_profile: impl Into<String>,
        to_workspace: Option<String>,
    ) -> Self {
        let from_profile = from_profile.into();
        let to_profile = to_profile.into();
        let message = match &to_workspace {
            Some(ws) => format!("Routed to {ws} · {to_profile}"),
            None => format!("Routed to {to_profile}"),
        };
        let undo_label = format!("Move to {from_profile}");
        Self {
            from_profile,
            to_profile,
            to_workspace,
            duration_ms: CROSS_PROFILE_TOAST_DURATION_MS,
            message,
            undo_label,
        }
    }
}

/// Non-hijacking secondary badge hint shown in `Ctrl+K` when `apply_to_internal = "hint"`
/// (`docs/routing-peek.md` §4: never yanks focus out of the current window).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InternalRouteHint {
    pub cleaned_url: String,
    pub target_workspace: String,
    pub target_profile: String,
    pub badge_label: String,
    pub matched_rule: MatchedRuleInfo,
}

/// Final deterministic decision emitted by the 4-stage external-link pipeline.
///
/// Notice that Little Omasium (`omasium --peek`) is structurally absent as an
/// automatic target — normal `xdg-open` links ALWAYS route to a normal tab,
/// existing tab reuse, OAuth guard, or explicit user chooser.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteDecision {
    /// Stage 2 OAuth/SSO Callback Guard routed unambiguously to the active human profile.
    OAuthActiveProfile {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_id: Option<WindowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        profile: String,
        focus: ExternalLinkFocus,
        url: String,
        reason: String,
    },
    /// Stage 2 OAuth/SSO Callback Guard detected multiple open human profiles and
    /// an ambiguous auth host — pop the 1-key Account Picker instead of guessing.
    OAuthAskProfile {
        candidates: Vec<ProfileChooserCandidate>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_profile: Option<String>,
        url: String,
        reason: String,
    },
    /// Stage 4 Exact-URL reuse of an existing clean, non-private, non-watched tab.
    ReuseTab {
        window_id: WindowId,
        tab_id: TabId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        profile: String,
        focus: ExternalLinkFocus,
        url: String,
    },
    /// Stage 3/4 Open a normal tab in the resolved workspace/profile/window.
    OpenTab {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_id: Option<WindowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        profile: String,
        focus: ExternalLinkFocus,
        url: String,
    },
    /// Stage 4 Unmatched external link with `on_ambiguous = "ask"` across multiple
    /// open human profiles — pop the 1-key destination chooser.
    AskDestination {
        candidates: Vec<DestinationCandidate>,
        allow_peek: bool,
        url: String,
        reason: String,
    },
}

/// Trace of Stage 2 OAuth / SSO Callback Guard evaluation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthGuardTrace {
    pub enabled: bool,
    pub triggered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<OAuthTriggerKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Trace of Stage 3 Site Routing Rule evaluation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleMatchTrace {
    pub skipped_by_oauth_guard: bool,
    pub evaluated_lua_rules: usize,
    pub evaluated_toml_rules: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<MatchedRuleInfo>,
}

/// Trace of Stage 4 Destination, Deduplication & Fallback resolution.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionTrace {
    pub reuse_checked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_tab_id: Option<TabId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_draft_tab_ids: Vec<TabId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_watched_tab_ids: Vec<TabId>,
    pub skipped_private_windows: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_human_profiles: Vec<String>,
    pub fallback_used: bool,
}

/// Complete, structured JSON-serializable explanation powering `omasium route test --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteExplanation {
    pub input_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    pub stage1_hygiene: HygieneResult,
    pub stage2_oauth_guard: OAuthGuardTrace,
    pub stage3_rule_match: RuleMatchTrace,
    pub stage4_resolution: ResolutionTrace,
    pub decision: RouteDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_profile_toast: Option<CrossProfileToast>,
    /// Hard invariant: ordinary `xdg-open` routing NEVER auto-opens Little Omasium.
    pub routed_to_little_omasium: bool,
}

impl RouteExplanation {
    /// Serialize this explanation as formatted JSON for `omasium route test --json`.
    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

/// Deterministic 4-stage external-link & declarative Site Routing Engine.
#[derive(Clone, Debug)]
pub struct RoutingEngine {
    config: OmasiumConfig,
    toml_rules: Vec<StoredRoutingRule>,
}

impl RoutingEngine {
    /// Create a routing engine from validated `config.lua` settings and optional
    /// `~/.config/omasium/routing.toml` rules (evaluated below `config.lua`).
    #[must_use]
    pub fn new(config: OmasiumConfig, toml_rules: Vec<StoredRoutingRule>) -> Self {
        Self { config, toml_rules }
    }

    /// Load `routing.toml` from `store` and build a [`RoutingEngine`].
    pub fn from_config_and_store(
        config: OmasiumConfig,
        store: &RoutingTomlStore,
    ) -> Result<Self, RoutingError> {
        let toml_rules = store.load_rules()?;
        Ok(Self::new(config, toml_rules))
    }

    /// Return the merged effective rule list in strict precedence order
    /// (`config.lua` first, then `routing.toml`), powering `omasium route list --json`.
    #[must_use]
    pub fn effective_rules(&self) -> Vec<EffectiveRule> {
        merge_rules_by_precedence(&self.config.routing.rules, &self.toml_rules)
    }

    /// Dry-run helper powering `omasium route test <url> [--from <app>] --json`.
    pub fn test_route(
        &self,
        url: &str,
        source_app: Option<&str>,
        ctx: &RoutingContext,
    ) -> Result<RouteExplanation, RoutingError> {
        let mut req = ExternalLinkRequest::new(url);
        if let Some(app) = source_app {
            req = req.with_source_app(app);
        }
        self.evaluate_external_link(&req, ctx)
    }

    /// Execute the full 4-stage External Link (`xdg-open`) Pipeline.
    pub fn evaluate_external_link(
        &self,
        req: &ExternalLinkRequest,
        ctx: &RoutingContext,
    ) -> Result<RouteExplanation, RoutingError> {
        // -----------------------------------------------------------------
        // Stage 1: URL Hygiene & Redirect Bounce Unwrapping
        // -----------------------------------------------------------------
        let stage1 = run_stage1_hygiene(&req.url)?;
        let default_focus = req
            .focus_override
            .unwrap_or(self.config.external_links.focus);

        let human_windows = ctx.human_windows_by_recency();
        let skipped_private_windows = ctx.windows.iter().filter(|w| w.is_private).count();
        let open_human_profiles = ctx.distinct_open_human_profiles();

        let active_human_window = human_windows.first().copied();
        let active_human_profile = active_human_window
            .map(|w| w.profile_name.clone())
            .or_else(|| ctx.active_profile_hint.clone())
            .unwrap_or_else(|| self.config.browsing.default_profile.clone());
        let active_human_workspace = active_human_window
            .and_then(|w| w.workspace_name.clone())
            .or_else(|| ctx.active_workspace_hint.clone());

        // -----------------------------------------------------------------
        // Stage 2: Built-in OAuth / SSO Callback Guard (BEFORE user rules)
        // -----------------------------------------------------------------
        if self.config.external_links.oauth_guard
            && let Some(oauth_hit) = detect_oauth_handshake(&stage1.cleaned_url)
        {
            let stage2 = OAuthGuardTrace {
                enabled: true,
                triggered: true,
                kind: Some(oauth_hit.kind),
                reason: Some(oauth_hit.reason.clone()),
            };
            let stage3 = RuleMatchTrace {
                skipped_by_oauth_guard: true,
                evaluated_lua_rules: 0,
                evaluated_toml_rules: 0,
                matched: None,
            };
            let stage4 = ResolutionTrace {
                reuse_checked: false,
                reused_tab_id: None,
                skipped_draft_tab_ids: Vec::new(),
                skipped_watched_tab_ids: Vec::new(),
                skipped_private_windows,
                open_human_profiles: open_human_profiles.clone(),
                fallback_used: false,
            };

            let decision = if let Some(hint_profile) = ctx.oauth_profile_hint.as_deref() {
                let target_win = human_windows
                    .iter()
                    .copied()
                    .find(|w| w.profile_name.eq_ignore_ascii_case(hint_profile));
                RouteDecision::OAuthActiveProfile {
                    window_id: target_win.map(|w| w.window_id),
                    workspace: target_win.and_then(|w| w.workspace_name.clone()),
                    profile: target_win
                        .map(|w| w.profile_name.clone())
                        .unwrap_or_else(|| hint_profile.to_owned()),
                    focus: req.focus_override.unwrap_or(ExternalLinkFocus::Activate),
                    url: stage1.cleaned_url.clone(),
                    reason: oauth_hit.reason,
                }
            } else if open_human_profiles.len() > 1 {
                let candidates = build_oauth_profile_candidates(&human_windows);
                RouteDecision::OAuthAskProfile {
                    candidates,
                    active_profile: Some(active_human_profile),
                    url: stage1.cleaned_url.clone(),
                    reason: format!(
                        "{}; multiple human profiles are open ({})",
                        oauth_hit.reason,
                        open_human_profiles.join(", ")
                    ),
                }
            } else {
                RouteDecision::OAuthActiveProfile {
                    window_id: active_human_window.map(|w| w.window_id),
                    workspace: active_human_workspace,
                    profile: active_human_profile,
                    focus: req.focus_override.unwrap_or(ExternalLinkFocus::Activate),
                    url: stage1.cleaned_url.clone(),
                    reason: oauth_hit.reason,
                }
            };

            return Ok(RouteExplanation {
                input_url: req.url.clone(),
                source_app: req.source_app.clone(),
                stage1_hygiene: stage1,
                stage2_oauth_guard: stage2,
                stage3_rule_match: stage3,
                stage4_resolution: stage4,
                decision,
                cross_profile_toast: None,
                routed_to_little_omasium: false,
            });
        }

        let stage2 = OAuthGuardTrace {
            enabled: self.config.external_links.oauth_guard,
            triggered: false,
            kind: None,
            reason: None,
        };

        // -----------------------------------------------------------------
        // Stage 3: First-Match-Wins Declarative Site Routing Rules
        //          (`config.lua` strictly above `routing.toml`)
        // -----------------------------------------------------------------
        let match_target = MatchTarget {
            scheme: &stage1.scheme,
            host: stage1.host.as_deref(),
            path: &stage1.path,
            source_app: req.source_app.as_deref(),
        };
        let (matched, evaluated_lua, evaluated_toml) =
            evaluate_first_match(&self.config.routing.rules, &self.toml_rules, &match_target);

        let stage3 = RuleMatchTrace {
            skipped_by_oauth_guard: false,
            evaluated_lua_rules: evaluated_lua,
            evaluated_toml_rules: evaluated_toml,
            matched: matched.clone(),
        };

        // -----------------------------------------------------------------
        // Stage 4: Destination, Exact-URL Tab Reuse, Fallback & Toast
        // -----------------------------------------------------------------
        let mut stage4 = ResolutionTrace {
            reuse_checked: false,
            reused_tab_id: None,
            skipped_draft_tab_ids: Vec::new(),
            skipped_watched_tab_ids: Vec::new(),
            skipped_private_windows,
            open_human_profiles: open_human_profiles.clone(),
            fallback_used: false,
        };

        // Case A: A declarative routing rule matched!
        if let Some(matched_info) = matched {
            let rule = &matched_info.rule;
            let focus = req.focus_override.or(rule.focus).unwrap_or(default_focus);

            let (target_workspace, target_profile, target_window) =
                if rule.workspace.eq_ignore_ascii_case("active") {
                    let ws = active_human_workspace.clone();
                    let prof = rule
                        .profile
                        .clone()
                        .unwrap_or_else(|| active_human_profile.clone());
                    let win = active_human_window
                        .filter(|w| w.profile_name.eq_ignore_ascii_case(&prof))
                        .or_else(|| find_best_window(&human_windows, ws.as_deref(), &prof));
                    (ws, prof, win)
                } else {
                    let ws_name = rule.workspace.clone();
                    let prof = self.resolve_workspace_profile(
                        &ws_name,
                        rule.profile.as_deref(),
                        &human_windows,
                    );
                    let win = find_best_window(&human_windows, Some(&ws_name), &prof);
                    (Some(ws_name), prof, win)
                };

            let cross_profile_toast = if !target_profile.eq_ignore_ascii_case(&active_human_profile)
            {
                Some(CrossProfileToast::new(
                    active_human_profile.clone(),
                    target_profile.clone(),
                    target_workspace.clone(),
                ))
            } else {
                None
            };

            if self.config.external_links.reuse_existing_tab
                && let Some(reused) = find_reusable_tab(
                    ctx,
                    &stage1.cleaned_url,
                    &target_profile,
                    target_workspace.as_deref(),
                    &mut stage4,
                )
            {
                return Ok(RouteExplanation {
                    input_url: req.url.clone(),
                    source_app: req.source_app.clone(),
                    stage1_hygiene: stage1.clone(),
                    stage2_oauth_guard: stage2,
                    stage3_rule_match: stage3,
                    stage4_resolution: stage4,
                    decision: RouteDecision::ReuseTab {
                        window_id: reused.window_id,
                        tab_id: reused.tab_id,
                        workspace: reused.workspace_name.clone().or(target_workspace),
                        profile: target_profile,
                        focus,
                        url: stage1.cleaned_url,
                    },
                    cross_profile_toast,
                    routed_to_little_omasium: false,
                });
            }

            return Ok(RouteExplanation {
                input_url: req.url.clone(),
                source_app: req.source_app.clone(),
                stage1_hygiene: stage1.clone(),
                stage2_oauth_guard: stage2,
                stage3_rule_match: stage3,
                stage4_resolution: stage4,
                decision: RouteDecision::OpenTab {
                    window_id: target_window.map(|w| w.window_id),
                    workspace: target_workspace,
                    profile: target_profile,
                    focus,
                    url: stage1.cleaned_url,
                },
                cross_profile_toast,
                routed_to_little_omasium: false,
            });
        }

        // Case B: No rule matched -> apply fallback & `on_ambiguous` policy.
        stage4.fallback_used = true;

        if open_human_profiles.len() > 1
            && self.config.routing.on_ambiguous == RoutingAmbiguousPolicy::Ask
        {
            let candidates = build_destination_candidates(&human_windows);
            return Ok(RouteExplanation {
                input_url: req.url.clone(),
                source_app: req.source_app.clone(),
                stage1_hygiene: stage1.clone(),
                stage2_oauth_guard: stage2,
                stage3_rule_match: stage3,
                stage4_resolution: stage4,
                decision: RouteDecision::AskDestination {
                    candidates,
                    allow_peek: self.config.peek.enabled,
                    url: stage1.cleaned_url,
                    reason: format!(
                        "unmatched external link with multiple open profiles ({}) and on_ambiguous = \"ask\"",
                        open_human_profiles.join(", ")
                    ),
                },
                cross_profile_toast: None,
                routed_to_little_omasium: false,
            });
        }

        // Exact-URL duplicate tab reuse in the last-active non-private window/profile.
        if self.config.external_links.reuse_existing_tab
            && let Some(reused) = find_reusable_tab(
                ctx,
                &stage1.cleaned_url,
                &active_human_profile,
                active_human_workspace.as_deref(),
                &mut stage4,
            )
        {
            return Ok(RouteExplanation {
                input_url: req.url.clone(),
                source_app: req.source_app.clone(),
                stage1_hygiene: stage1.clone(),
                stage2_oauth_guard: stage2,
                stage3_rule_match: stage3,
                stage4_resolution: stage4,
                decision: RouteDecision::ReuseTab {
                    window_id: reused.window_id,
                    tab_id: reused.tab_id,
                    workspace: reused.workspace_name.clone().or(active_human_workspace),
                    profile: active_human_profile,
                    focus: default_focus,
                    url: stage1.cleaned_url,
                },
                cross_profile_toast: None,
                routed_to_little_omasium: false,
            });
        }

        Ok(RouteExplanation {
            input_url: req.url.clone(),
            source_app: req.source_app.clone(),
            stage1_hygiene: stage1.clone(),
            stage2_oauth_guard: stage2,
            stage3_rule_match: stage3,
            stage4_resolution: stage4,
            decision: RouteDecision::OpenTab {
                window_id: active_human_window.map(|w| w.window_id),
                workspace: active_human_workspace,
                profile: active_human_profile,
                focus: default_focus,
                url: stage1.cleaned_url,
            },
            cross_profile_toast: None,
            routed_to_little_omasium: false,
        })
    }

    /// Evaluate non-hijacking internal `Ctrl+K` / `Ctrl+T` routing hints
    /// (`routing.apply_to_internal = "hint" | false`, `docs/routing-peek.md` §4).
    ///
    /// Never hijacks or redirects navigation — returns `Ok(None)` when disabled,
    /// on OAuth URLs, when no rule matches, or when the matched target is already
    /// the current workspace and profile.
    pub fn evaluate_internal_hint(
        &self,
        raw_url: &str,
        current_workspace: Option<&str>,
        current_profile: &str,
    ) -> Result<Option<InternalRouteHint>, RoutingError> {
        if self.config.routing.apply_to_internal == RoutingInternalPolicy::Off {
            return Ok(None);
        }

        let hygiene = run_stage1_hygiene(raw_url)?;
        if self.config.external_links.oauth_guard
            && detect_oauth_handshake(&hygiene.cleaned_url).is_some()
        {
            return Ok(None);
        }

        let target = MatchTarget {
            scheme: &hygiene.scheme,
            host: hygiene.host.as_deref(),
            path: &hygiene.path,
            source_app: None,
        };
        let (Some(matched_info), _, _) =
            evaluate_first_match(&self.config.routing.rules, &self.toml_rules, &target)
        else {
            return Ok(None);
        };

        if matched_info.rule.workspace.eq_ignore_ascii_case("active") {
            return Ok(None);
        }

        let target_workspace = matched_info.rule.workspace.clone();
        let target_profile = self.resolve_workspace_profile(
            &target_workspace,
            matched_info.rule.profile.as_deref(),
            &[],
        );

        let same_ws =
            current_workspace.is_some_and(|ws| ws.eq_ignore_ascii_case(&target_workspace));
        let same_prof = current_profile.eq_ignore_ascii_case(&target_profile);
        if same_ws && same_prof {
            return Ok(None);
        }

        let badge_label = format!("→ {target_workspace} ({target_profile})");
        Ok(Some(InternalRouteHint {
            cleaned_url: hygiene.cleaned_url,
            target_workspace,
            target_profile,
            badge_label,
            matched_rule: matched_info,
        }))
    }

    fn resolve_workspace_profile(
        &self,
        workspace_name: &str,
        explicit_profile: Option<&str>,
        open_windows: &[&OpenWindowInfo],
    ) -> String {
        if let Some(p) = explicit_profile.map(str::trim).filter(|s| !s.is_empty()) {
            return p.to_owned();
        }
        if let Some(p) = self.config.workspace_profile(workspace_name) {
            return p.to_owned();
        }
        if let Some(win) = open_windows.iter().find(|w| {
            w.workspace_name
                .as_deref()
                .is_some_and(|ws| ws.eq_ignore_ascii_case(workspace_name))
        }) {
            return win.profile_name.clone();
        }
        self.config.browsing.default_profile.clone()
    }
}

fn find_best_window<'a>(
    human_windows: &[&'a OpenWindowInfo],
    workspace: Option<&str>,
    profile: &str,
) -> Option<&'a OpenWindowInfo> {
    if let Some(ws) = workspace {
        // 1. Exact workspace + profile match.
        if let Some(w) = human_windows.iter().copied().find(|w| {
            w.workspace_name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(ws))
                && w.profile_name.eq_ignore_ascii_case(profile)
        }) {
            return Some(w);
        }
        // 2. Exact workspace match (when window profile matches workspace fallback).
        if let Some(w) = human_windows.iter().copied().find(|w| {
            w.workspace_name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(ws))
        }) {
            return Some(w);
        }
    }
    // 3. Most recent non-private window on the target profile.
    human_windows
        .iter()
        .copied()
        .find(|w| w.profile_name.eq_ignore_ascii_case(profile))
}

fn find_reusable_tab<'a>(
    ctx: &'a RoutingContext,
    cleaned_target_url: &str,
    target_profile: &str,
    target_workspace: Option<&str>,
    trace: &mut ResolutionTrace,
) -> Option<&'a OpenTabInfo> {
    trace.reuse_checked = true;

    for tab in &ctx.tabs {
        if tab.is_private {
            continue;
        }
        if !tab.profile_name.eq_ignore_ascii_case(target_profile) {
            continue;
        }
        if let Some(target_ws) = target_workspace
            && tab
                .workspace_name
                .as_deref()
                .is_some_and(|tab_ws| !tab_ws.eq_ignore_ascii_case(target_ws))
        {
            continue;
        }
        if target_workspace.is_some() && tab.workspace_name.is_none() {
            continue;
        }

        if !exact_cleaned_url_matches(&tab.url, cleaned_target_url) {
            continue;
        }

        if tab.has_unsaved_draft {
            trace.skipped_draft_tab_ids.push(tab.tab_id);
            continue;
        }
        if tab.has_active_cli_watch {
            trace.skipped_watched_tab_ids.push(tab.tab_id);
            continue;
        }

        trace.reused_tab_id = Some(tab.tab_id);
        return Some(tab);
    }

    None
}

fn exact_cleaned_url_matches(open_tab_url: &str, cleaned_target_url: &str) -> bool {
    if open_tab_url == cleaned_target_url {
        return true;
    }
    run_stage1_hygiene(open_tab_url)
        .map(|h| h.cleaned_url == cleaned_target_url)
        .unwrap_or(false)
}

fn build_oauth_profile_candidates(
    human_windows: &[&OpenWindowInfo],
) -> Vec<ProfileChooserCandidate> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for win in human_windows {
        if !seen.insert(win.profile_name.clone()) {
            continue;
        }
        let key_idx = out.len() + 1;
        let shortcut_key =
            char::from_digit(u32::try_from(key_idx).unwrap_or(9).min(9), 10).unwrap_or('9');
        out.push(ProfileChooserCandidate {
            shortcut_key,
            profile: win.profile_name.clone(),
            workspace: win.workspace_name.clone(),
            window_id: Some(win.window_id),
        });
    }
    out
}

fn build_destination_candidates(human_windows: &[&OpenWindowInfo]) -> Vec<DestinationCandidate> {
    let mut out = Vec::new();
    for (idx, win) in human_windows.iter().enumerate() {
        let shortcut_key =
            char::from_digit(u32::try_from(idx + 1).unwrap_or(9).min(9), 10).unwrap_or('9');
        let label = match &win.workspace_name {
            Some(ws) => format!("{ws} ({})", win.profile_name),
            None => win.profile_name.clone(),
        };
        out.push(DestinationCandidate {
            shortcut_key,
            window_id: win.window_id,
            workspace: win.workspace_name.clone(),
            profile: win.profile_name.clone(),
            label,
        });
    }
    out
}

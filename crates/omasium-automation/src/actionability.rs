//! 5-step Playwright-grade actionability state machine, CEF 158 CDP
//! actionability command planner, pluggable [`PageBackend`] trait, and
//! deterministic [`FakePageBackend`] for headless testing (`docs/cli.md`).

use crate::error::{ActionabilityCheck, AutomationError, CancelToken, CandidateSummary};
use crate::locator::{
    AriaSnapshot, CdpCommand, Locator, LocatorFilter, LocatorSegment, SelectorAtom, SnapshotNode,
    normalize_snapshot_ref, normalize_ws, resolve_strict, text_matches,
};
use crate::network::{
    ConsoleEvent, DialogEvent, DownloadEvent, NetworkRequest, NetworkResponse, PageErrorEvent,
    PageEvent, PendingRouteRequest, PopupEvent, RequestEvent, ResponseEvent, RouteAction,
    RouteHandler, RouteId, RouteRegistry, UrlPattern, resolve_route_action,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// CSS layout bounding box in logical viewport pixels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoundingBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl BoundingBox {
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[must_use]
    pub fn is_non_empty(&self) -> bool {
        self.width > 0.0 && self.height > 0.0
    }

    #[must_use]
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    #[must_use]
    pub fn contains_point(&self, px: f64, py: f64) -> bool {
        self.is_non_empty()
            && px >= self.x
            && px <= self.x + self.width
            && py >= self.y
            && py <= self.y + self.height
    }

    /// Compare two bounding boxes within `epsilon` logical pixels.
    #[must_use]
    pub fn approx_eq(&self, other: &Self, epsilon: f64) -> bool {
        (self.x - other.x).abs() <= epsilon
            && (self.y - other.y).abs() <= epsilon
            && (self.width - other.width).abs() <= epsilon
            && (self.height - other.height).abs() <= epsilon
    }
}

/// Computed CSS/ARIA visibility flags checked in actionability step 2 (`Visible`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputedVisibility {
    pub display_none: bool,
    pub visibility_hidden: bool,
    pub opacity: f64,
    pub aria_hidden: bool,
}

impl Default for ComputedVisibility {
    fn default() -> Self {
        Self {
            display_none: false,
            visibility_hidden: false,
            opacity: 1.0,
            aria_hidden: false,
        }
    }
}

impl ComputedVisibility {
    /// Return `Ok(())` if the element is visibly rendered, or a diagnostic reason otherwise.
    pub fn check_visible(&self, bbox: Option<BoundingBox>) -> Result<(), String> {
        if self.display_none {
            return Err("element has computed display: none".to_owned());
        }
        if self.visibility_hidden {
            return Err("element has computed visibility: hidden".to_owned());
        }
        if self.opacity <= 0.0 {
            return Err(format!("element has computed opacity: {}", self.opacity));
        }
        if self.aria_hidden {
            return Err("element is hidden via aria-hidden=\"true\"".to_owned());
        }
        match bbox {
            None => Err("element has no layout bounding box".to_owned()),
            Some(b) if !b.is_non_empty() => Err(format!(
                "element has zero-area bounding box ({}x{})",
                b.width, b.height
            )),
            Some(_) => Ok(()),
        }
    }
}

/// Live probe of a single DOM/AX candidate element observed on a frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ElementProbe {
    pub node_id: String,
    pub frame_id: String,
    pub frame_url: Option<String>,
    pub document_revision: u64,
    pub ref_id: Option<String>,
    pub role: String,
    pub name: String,
    pub tag: String,
    pub text: String,
    pub value: Option<String>,
    pub in_shadow_dom: bool,
    pub attached: bool,
    pub bounding_box: Option<BoundingBox>,
    pub visibility: ComputedVisibility,
    pub disabled: bool,
    pub checked: Option<bool>,
}

impl ElementProbe {
    #[must_use]
    pub fn to_candidate_summary(&self) -> CandidateSummary {
        let preview = normalize_ws(&self.text);
        let text_preview = if preview.len() > 64 {
            format!("{}...", &preview[..61])
        } else {
            preview
        };
        CandidateSummary {
            node_id: self.node_id.clone(),
            ref_id: self.ref_id.clone(),
            role: self.role.clone(),
            name: self.name.clone(),
            frame_id: self.frame_id.clone(),
            frame_url: self.frame_url.clone(),
            in_shadow_dom: self.in_shadow_dom,
            tag: Some(self.tag.clone()),
            text_preview,
        }
    }
}

/// Verified, document-revision-pinned target handed to backend dispatch methods
/// once all required actionability checks pass.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionTarget {
    pub tab_id: String,
    pub frame_id: String,
    pub node_id: String,
    pub document_revision: u64,
    pub point: (f64, f64),
    pub locator_summary: String,
}

/// Target state for `locator:wait_for(opts)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitState {
    Attached,
    #[default]
    Visible,
    Hidden,
    Detached,
}

impl WaitState {
    pub fn parse(raw: &str) -> Result<Self, AutomationError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "attached" => Ok(Self::Attached),
            "visible" => Ok(Self::Visible),
            "hidden" => Ok(Self::Hidden),
            "detached" => Ok(Self::Detached),
            other => Err(AutomationError::InvalidLocator(format!(
                "unknown wait_for state '{other}' (expected attached|visible|hidden|detached)"
            ))),
        }
    }
}

/// Interaction type determining which subset of the 5 actionability checks applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Click,
    DblClick,
    Fill,
    Type,
    Press,
    Check,
    Uncheck,
    Hover,
    Focus,
    ReadText,
    WaitFor(WaitState),
}

impl ActionKind {
    /// Return the ordered Playwright actionability checks required before dispatching this action.
    #[must_use]
    pub const fn required_checks(self) -> &'static [ActionabilityCheck] {
        use ActionabilityCheck::*;
        match self {
            Self::Click
            | Self::DblClick
            | Self::Fill
            | Self::Type
            | Self::Press
            | Self::Check
            | Self::Uncheck => &[Attached, Visible, Stable, Enabled, ReceivesEvents],
            Self::Hover => &[Attached, Visible, Stable, ReceivesEvents],
            Self::Focus => &[Attached, Visible, Enabled],
            Self::ReadText => &[Attached],
            Self::WaitFor(WaitState::Attached) => &[Attached],
            Self::WaitFor(WaitState::Visible) => &[Attached, Visible],
            Self::WaitFor(WaitState::Hidden | WaitState::Detached) => &[],
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::DblClick => "dblclick",
            Self::Fill => "fill",
            Self::Type => "type",
            Self::Press => "press",
            Self::Check => "check",
            Self::Uncheck => "uncheck",
            Self::Hover => "hover",
            Self::Focus => "focus",
            Self::ReadText => "text_content",
            Self::WaitFor(WaitState::Attached) => "wait_for(attached)",
            Self::WaitFor(WaitState::Visible) => "wait_for(visible)",
            Self::WaitFor(WaitState::Hidden) => "wait_for(hidden)",
            Self::WaitFor(WaitState::Detached) => "wait_for(detached)",
        }
    }
}

/// Options controlling actionability waiting and dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionOptions {
    pub timeout_ms: u64,
    pub poll_interval_ms: u64,
    /// When true, skips Visible/Stable/Enabled/ReceivesEvents (still requires Attached).
    pub force: bool,
    /// When true, runs all actionability checks without dispatching the final input event.
    pub trial: bool,
}

impl Default for ActionOptions {
    fn default() -> Self {
        Self {
            timeout_ms: 5_000,
            poll_interval_ms: 2,
            force: false,
            trial: false,
        }
    }
}

/// Result returned by `page:goto(url)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationResult {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub document_revision: u64,
    pub http_status: u16,
}

/// Metadata describing a live tab's identity, profile, and privacy posture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabMeta {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub document_revision: u64,
    pub is_private: bool,
    pub profile_name: String,
    pub is_disposable_dev_profile: bool,
}

/// Options for `page:screenshot(opts)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotOptions {
    /// Select a single visible element in the main document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default)]
    pub full_page: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default = "default_png")]
    pub format: String,
}

fn default_png() -> String {
    "png".to_owned()
}

/// Captured screenshot bytes and metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotArtifact {
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    #[serde(skip_serializing)]
    pub bytes: Vec<u8>,
    pub bytes_len: usize,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Subscription handle returned by [`PageBackend::subscribe_events`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventSubscriptionId(pub u64);

/// Pluggable page/browser backend driving the 5-step actionability engine,
/// race-free compound waiters, network routes, and Lua 5.4 runtime.
pub trait PageBackend {
    /// Return the default/current tab ID, if one exists.
    fn current_tab_id(&self) -> Option<String>;

    /// Return metadata for `tab_id`.
    fn tab_meta(&self, tab_id: &str) -> Result<TabMeta, AutomationError>;

    /// Open a new tab navigated to `url` and return its `tab_id`.
    fn open_tab(&mut self, url: &str) -> Result<String, AutomationError>;

    /// Navigate `tab_id` to `url`.
    fn goto(&mut self, tab_id: &str, url: &str) -> Result<NavigationResult, AutomationError>;

    /// Return the current HTML source of `tab_id` (consumed by `omasium-extract`).
    fn page_html(&self, tab_id: &str) -> Result<String, AutomationError>;

    /// Capture an ARIA snapshot with compact `@eN` refs pinned to the current document revision.
    fn snapshot(&mut self, tab_id: &str) -> Result<AriaSnapshot, AutomationError>;

    /// Return a bounded slice and the total number of visible nodes. Backends
    /// that can query the document directly may also support a CSS root.
    fn snapshot_page(
        &mut self,
        tab_id: &str,
        offset: usize,
        limit: usize,
        selector: Option<&str>,
    ) -> Result<(AriaSnapshot, usize), AutomationError> {
        if selector.is_some() {
            return Err(AutomationError::Unsupported(
                "Scoped snapshots require a live document".into(),
            ));
        }
        let snap = self.snapshot(tab_id)?;
        let total = snap.nodes.len();
        let nodes = snap.nodes.into_iter().skip(offset).take(limit).collect();
        Ok((
            AriaSnapshot::new(
                snap.tab_id,
                snap.url,
                snap.title,
                snap.document_revision,
                nodes,
            ),
            total,
        ))
    }

    /// Read structured, visibility-filtered rendered text (light DOM, open Shadow DOM,
    /// `<dl>`, tables, dialogs, control states, masked sensitive inputs) from `tab_id`.
    fn read_scoped_text(
        &mut self,
        _tab_id: &str,
        _args: &serde_json::Value,
    ) -> Result<serde_json::Value, AutomationError> {
        Err(AutomationError::Unsupported(
            "Scoped rendered text extraction requires a live document".into(),
        ))
    }

    /// Select an option by exact visible label on a native `<select>` (light or open
    /// Shadow DOM) or ARIA combobox/listbox, returning post-selection readback.
    fn select_option(
        &mut self,
        _tab_id: &str,
        _target: &ActionTarget,
        _label: &str,
    ) -> Result<serde_json::Value, AutomationError> {
        Err(AutomationError::Unsupported(
            "Option selection requires a live document".into(),
        ))
    }

    /// Scroll only when the target's center is clipped. A layout change
    /// invalidates all previous samples and requires a fresh hit test.
    fn reveal_for_input(&mut self, _tab_id: &str, _node_id: &str) -> Result<bool, AutomationError> {
        Ok(false)
    }

    /// Resolve a composable [`Locator`] against the live DOM/AX tree of `tab_id`.
    fn resolve_locator(
        &mut self,
        tab_id: &str,
        locator: &Locator,
    ) -> Result<Vec<ElementProbe>, AutomationError>;

    /// Advance one animation/layout frame (used between actionability retries and stability checks).
    fn advance_frame(&mut self, tab_id: &str);

    /// Perform a pointer hit-test at `(x, y)` inside `frame_id`, returning the top-most hit `node_id`.
    fn hit_test(&self, tab_id: &str, frame_id: &str, x: f64, y: f64) -> Option<String>;

    /// Return true if `candidate_id` is `ancestor_id` or a descendant of `ancestor_id` in `frame_id`.
    fn is_descendant_or_self(
        &self,
        tab_id: &str,
        frame_id: &str,
        ancestor_id: &str,
        candidate_id: &str,
    ) -> bool;

    /// Dispatch a single click to an already-verified [`ActionTarget`].
    fn dispatch_click(&mut self, target: &ActionTarget) -> Result<(), AutomationError>;

    /// Activation path taken by the most recent [`PageBackend::dispatch_click`] (`"pointer"` or `"dom_fallback"`).
    fn last_click_activation_mode(&self) -> &'static str {
        "pointer"
    }

    /// Dispatch a single value fill to an already-verified [`ActionTarget`].
    fn dispatch_fill(&mut self, target: &ActionTarget, value: &str) -> Result<(), AutomationError>;

    /// Dispatch keystroke typing to an already-verified [`ActionTarget`].
    fn dispatch_type(&mut self, target: &ActionTarget, text: &str) -> Result<(), AutomationError>;

    /// Dispatch a key press chord to an already-verified [`ActionTarget`].
    fn dispatch_press(&mut self, target: &ActionTarget, key: &str) -> Result<(), AutomationError>;

    /// Set checkbox/radio checked state on an already-verified [`ActionTarget`].
    fn dispatch_set_checked(
        &mut self,
        target: &ActionTarget,
        checked: bool,
    ) -> Result<(), AutomationError>;

    /// Move pointer to hover over an already-verified [`ActionTarget`].
    fn dispatch_hover(&mut self, target: &ActionTarget) -> Result<(), AutomationError>;

    /// Focus an already-verified [`ActionTarget`].
    fn dispatch_focus(&mut self, target: &ActionTarget) -> Result<(), AutomationError>;

    /// Read text content of a resolved target.
    fn read_text_content(&self, target: &ActionTarget) -> Result<Option<String>, AutomationError>;

    /// Capture a screenshot of `tab_id`.
    fn capture_screenshot(
        &mut self,
        tab_id: &str,
        opts: &ScreenshotOptions,
    ) -> Result<ScreenshotArtifact, AutomationError>;

    /// Evaluate JavaScript in `tab_id`. Callers MUST verify `SessionAuthority::check_dev_eval`
    /// BEFORE invoking this method.
    fn eval_js(&mut self, tab_id: &str, script: &str) -> Result<Value, AutomationError>;

    /// Subscribe to page events on `tab_id` (MUST be called BEFORE triggering actions).
    fn subscribe_events(&mut self, tab_id: &str) -> Result<EventSubscriptionId, AutomationError>;

    /// Unsubscribe an event listener.
    fn unsubscribe_events(&mut self, tab_id: &str, sub_id: EventSubscriptionId);

    /// Drain buffered events delivered since the previous poll for `sub_id`.
    fn poll_events(&mut self, tab_id: &str, sub_id: EventSubscriptionId) -> Vec<PageEvent>;

    /// Live queues can close on navigation, disconnection or overflow.
    fn poll_events_checked(
        &mut self,
        tab_id: &str,
        sub_id: EventSubscriptionId,
    ) -> Result<Vec<PageEvent>, AutomationError> {
        Ok(self.poll_events(tab_id, sub_id))
    }

    /// Register a network interception route on `tab_id`.
    fn add_route(
        &mut self,
        tab_id: &str,
        pattern: UrlPattern,
        handler: RouteHandler,
    ) -> Result<RouteId, AutomationError>;

    /// Remove a previously registered network interception route on `tab_id`.
    fn remove_route(&mut self, tab_id: &str, route_id: RouteId) -> bool;

    /// Dispatch a network request from `tab_id` through active routes and upstream fallback.
    /// Returns `Ok(Some(response))` when resolved immediately, or `Ok(None)` when queued
    /// for a host-managed (Lua) route handler.
    fn dispatch_network_request(
        &mut self,
        tab_id: &str,
        request: NetworkRequest,
    ) -> Result<Option<NetworkResponse>, AutomationError>;

    /// Pop the next pending request awaiting a host-managed (Lua) route callback.
    fn pop_pending_route(&mut self, tab_id: &str) -> Option<PendingRouteRequest>;

    /// Complete a previously popped pending route request with the handler's [`RouteAction`].
    fn complete_pending_route(
        &mut self,
        tab_id: &str,
        pending_id: u64,
        action: RouteAction,
    ) -> Result<NetworkResponse, AutomationError>;
}

// -----------------------------------------------------------------------------
// 5-Step Actionability Engine
// -----------------------------------------------------------------------------

/// Result of one full actionability verification cycle, capturing the verified
/// target and how many frames were observed.
#[derive(Clone, Debug)]
pub struct ActionabilityOutcome {
    pub target: ActionTarget,
    pub frames_observed: u64,
    pub checks_passed: Vec<ActionabilityCheck>,
}

/// Core 5-step Playwright actionability state machine (`Attached` -> `Visible`
/// -> `Stable` [2 consecutive identical frames] -> `Enabled` -> `ReceivesEvents`).
///
/// Guarantees:
/// - Aborts immediately on cancellation / human takeover (`CancelToken`).
/// - Never repeats a dispatched action on an uncertain post-commit outcome.
/// - Returns structured `Timeout { failing_check, last_reason }` diagnostics.
pub struct ActionabilityEngine;

impl ActionabilityEngine {
    /// Wait until `locator` satisfies all required actionability checks for `kind`,
    /// returning a verified [`ActionTarget`] pinned to its exact `document_revision`.
    pub fn ensure_actionable<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: &str,
        locator: &Locator,
        kind: ActionKind,
        opts: &ActionOptions,
        cancel: &CancelToken,
    ) -> Result<ActionabilityOutcome, AutomationError> {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(opts.timeout_ms);
        let checks = if opts.force {
            &[ActionabilityCheck::Attached][..]
        } else {
            kind.required_checks()
        };

        let mut prev_stable_sample: Option<(String, u64, BoundingBox)> = None;
        let mut frames_observed: u64 = 0;

        loop {
            cancel.check()?;
            frames_observed += 1;

            let mut probes = match backend.resolve_locator(tab_id, locator) {
                Ok(p) => p,
                Err(err @ AutomationError::StaleSnapshotRef { .. })
                | Err(err @ AutomationError::StaleDocument { .. })
                | Err(err @ AutomationError::InvalidLocator(_))
                | Err(err @ AutomationError::UnknownTab(_)) => return Err(err),
                Err(err) => {
                    prev_stable_sample = None;
                    let reason = err.to_string();
                    Self::check_deadline_and_step(
                        backend,
                        tab_id,
                        start,
                        deadline,
                        opts,
                        kind,
                        Some(ActionabilityCheck::Attached),
                        &reason,
                        cancel,
                    )?;
                    continue;
                }
            };

            // Responsive pages often keep a hidden copy of each control. Keep
            // strict ambiguity for two visible matches and preserve diagnostics
            // when the only match is hidden.
            if probes.len() > 1 && checks.contains(&ActionabilityCheck::Visible) {
                let visible = |p: &ElementProbe| {
                    p.attached && p.visibility.check_visible(p.bounding_box).is_ok()
                };
                if probes.iter().any(visible) {
                    probes.retain(visible);
                }
            }
            let probe = match resolve_strict(locator, probes, ElementProbe::to_candidate_summary) {
                Ok(single) => single,
                // Strict-mode ambiguity fails immediately with candidate summaries (Playwright behavior).
                Err(err @ AutomationError::AmbiguousMatch { .. }) => return Err(err),
                Err(AutomationError::NotFound { .. }) => {
                    // A replacement element cannot acquire a detached ref,
                    // even when it occupies the same slot in the document.
                    if let Some((id, _)) = locator.as_snapshot_ref()
                        && locator.segments[0].filters.is_empty()
                        && locator.segments[0].nth.is_none()
                    {
                        return Err(AutomationError::DetachedSnapshotRef(id.to_owned()));
                    }
                    prev_stable_sample = None;
                    let reason = format!("element '{locator}' not found / not attached");
                    Self::check_deadline_and_step(
                        backend,
                        tab_id,
                        start,
                        deadline,
                        opts,
                        kind,
                        Some(ActionabilityCheck::Attached),
                        &reason,
                        cancel,
                    )?;
                    continue;
                }
                Err(other) => return Err(other),
            };

            let mut failed: Option<(ActionabilityCheck, String)> = None;
            let mut action_point = (0.0, 0.0);

            for &check in checks {
                match check {
                    ActionabilityCheck::Attached => {
                        if !probe.attached {
                            prev_stable_sample = None;
                            failed = Some((
                                ActionabilityCheck::Attached,
                                format!("node '{}' is detached from DOM", probe.node_id),
                            ));
                            break;
                        }
                    }
                    ActionabilityCheck::Visible => {
                        if let Err(reason) = probe.visibility.check_visible(probe.bounding_box) {
                            prev_stable_sample = None;
                            failed = Some((ActionabilityCheck::Visible, reason));
                            break;
                        }
                        if prev_stable_sample.is_none()
                            && checks.contains(&ActionabilityCheck::ReceivesEvents)
                            && !probe.disabled
                            && !opts.trial
                            && backend.reveal_for_input(tab_id, &probe.node_id)?
                        {
                            failed = Some((
                                ActionabilityCheck::Stable,
                                "Scrolled target into view. Waiting for layout.".into(),
                            ));
                            break;
                        }
                        if let Some(bbox) = probe.bounding_box {
                            action_point = bbox.center();
                        }
                    }
                    ActionabilityCheck::Stable => {
                        let Some(bbox) = probe.bounding_box else {
                            prev_stable_sample = None;
                            failed = Some((
                                ActionabilityCheck::Stable,
                                "cannot verify stability without bounding box".to_owned(),
                            ));
                            break;
                        };
                        let is_stable = matches!(
                            &prev_stable_sample,
                            Some((prev_id, prev_rev, prev_box))
                                if prev_id == &probe.node_id
                                    && *prev_rev == probe.document_revision
                                    && prev_box.approx_eq(&bbox, 0.01)
                        );
                        prev_stable_sample =
                            Some((probe.node_id.clone(), probe.document_revision, bbox));
                        if !is_stable {
                            failed = Some((
                                ActionabilityCheck::Stable,
                                format!(
                                    "waiting for 2 consecutive stable frames (box={:.1},{:.1} {:.1}x{:.1})",
                                    bbox.x, bbox.y, bbox.width, bbox.height
                                ),
                            ));
                            break;
                        }
                        action_point = bbox.center();
                    }
                    ActionabilityCheck::Enabled => {
                        if probe.disabled {
                            failed = Some((
                                ActionabilityCheck::Enabled,
                                format!("element '{}' is disabled", probe.node_id),
                            ));
                            break;
                        }
                    }
                    ActionabilityCheck::ReceivesEvents => {
                        let (cx, cy) = probe
                            .bounding_box
                            .map(|b| b.center())
                            .unwrap_or(action_point);
                        action_point = (cx, cy);
                        match backend.hit_test(tab_id, &probe.frame_id, cx, cy) {
                            Some(hit_id)
                                if hit_id == probe.node_id
                                    || backend.is_descendant_or_self(
                                        tab_id,
                                        &probe.frame_id,
                                        &probe.node_id,
                                        &hit_id,
                                    ) => {}
                            Some(occluder) => {
                                failed = Some((
                                    ActionabilityCheck::ReceivesEvents,
                                    format!(
                                        "pointer at ({cx:.1}, {cy:.1}) intercepted by occluding element '{occluder}'"
                                    ),
                                ));
                                break;
                            }
                            None => {
                                failed = Some((
                                    ActionabilityCheck::ReceivesEvents,
                                    format!(
                                        "hit-test at ({cx:.1}, {cy:.1}) missed target element '{}'",
                                        probe.node_id
                                    ),
                                ));
                                break;
                            }
                        }
                    }
                }
            }

            if let Some((check, reason)) = failed {
                Self::check_deadline_and_step(
                    backend,
                    tab_id,
                    start,
                    deadline,
                    opts,
                    kind,
                    Some(check),
                    &reason,
                    cancel,
                )?;
                continue;
            }

            // Final cancellation barrier right before returning target for dispatch.
            cancel.check()?;
            return Ok(ActionabilityOutcome {
                target: ActionTarget {
                    tab_id: tab_id.to_owned(),
                    frame_id: probe.frame_id,
                    node_id: probe.node_id,
                    document_revision: probe.document_revision,
                    point: action_point,
                    locator_summary: locator.to_string(),
                },
                frames_observed,
                checks_passed: checks.to_vec(),
            });
        }
    }

    /// Wait for `Hidden` or `Detached` states (used by `locator:wait_for({ state = "hidden" | "detached" })`).
    pub fn wait_for_state<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: &str,
        locator: &Locator,
        state: WaitState,
        opts: &ActionOptions,
        cancel: &CancelToken,
    ) -> Result<(), AutomationError> {
        match state {
            WaitState::Attached | WaitState::Visible => {
                Self::ensure_actionable(
                    backend,
                    tab_id,
                    locator,
                    ActionKind::WaitFor(state),
                    opts,
                    cancel,
                )?;
                Ok(())
            }
            WaitState::Hidden | WaitState::Detached => {
                let start = Instant::now();
                let deadline = start + Duration::from_millis(opts.timeout_ms);
                loop {
                    cancel.check()?;
                    let probes = backend.resolve_locator(tab_id, locator)?;
                    let satisfied = match state {
                        WaitState::Detached => {
                            probes.is_empty() || probes.iter().all(|p| !p.attached)
                        }
                        WaitState::Hidden => {
                            probes.is_empty()
                                || probes.iter().all(|p| {
                                    !p.attached
                                        || p.visibility.check_visible(p.bounding_box).is_err()
                                })
                        }
                        _ => unreachable!(),
                    };
                    if satisfied {
                        return Ok(());
                    }
                    let check = match state {
                        WaitState::Detached => ActionabilityCheck::Attached,
                        _ => ActionabilityCheck::Visible,
                    };
                    let reason = format!("element '{locator}' is still present/visible");
                    Self::check_deadline_and_step(
                        backend,
                        tab_id,
                        start,
                        deadline,
                        opts,
                        ActionKind::WaitFor(state),
                        Some(check),
                        &reason,
                        cancel,
                    )?;
                }
            }
        }
    }

    /// Execute click with full 5-step actionability. Dispatches AT MOST ONCE (never repeats
    /// a submission on uncertain post-commit outcome).
    pub fn click<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: &str,
        locator: &Locator,
        opts: &ActionOptions,
        cancel: &CancelToken,
    ) -> Result<ActionabilityOutcome, AutomationError> {
        let outcome =
            Self::ensure_actionable(backend, tab_id, locator, ActionKind::Click, opts, cancel)?;
        if !opts.trial {
            cancel.check()?;
            backend.dispatch_click(&outcome.target)?;
        }
        Ok(outcome)
    }

    /// Execute fill with full 5-step actionability (single committed dispatch).
    pub fn fill<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: &str,
        locator: &Locator,
        value: &str,
        opts: &ActionOptions,
        cancel: &CancelToken,
    ) -> Result<ActionabilityOutcome, AutomationError> {
        let outcome =
            Self::ensure_actionable(backend, tab_id, locator, ActionKind::Fill, opts, cancel)?;
        if !opts.trial {
            cancel.check()?;
            backend.dispatch_fill(&outcome.target, value)?;
        }
        Ok(outcome)
    }

    /// Execute type with full 5-step actionability (single committed dispatch).
    pub fn type_text<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: &str,
        locator: &Locator,
        text: &str,
        opts: &ActionOptions,
        cancel: &CancelToken,
    ) -> Result<ActionabilityOutcome, AutomationError> {
        let outcome =
            Self::ensure_actionable(backend, tab_id, locator, ActionKind::Type, opts, cancel)?;
        if !opts.trial {
            cancel.check()?;
            backend.dispatch_type(&outcome.target, text)?;
        }
        Ok(outcome)
    }

    /// Execute press with full 5-step actionability (single committed dispatch).
    pub fn press<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: &str,
        locator: &Locator,
        key: &str,
        opts: &ActionOptions,
        cancel: &CancelToken,
    ) -> Result<ActionabilityOutcome, AutomationError> {
        let outcome =
            Self::ensure_actionable(backend, tab_id, locator, ActionKind::Press, opts, cancel)?;
        if !opts.trial {
            cancel.check()?;
            backend.dispatch_press(&outcome.target, key)?;
        }
        Ok(outcome)
    }

    /// Execute check/uncheck with full 5-step actionability (single committed dispatch).
    pub fn set_checked<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: &str,
        locator: &Locator,
        checked: bool,
        opts: &ActionOptions,
        cancel: &CancelToken,
    ) -> Result<ActionabilityOutcome, AutomationError> {
        let kind = if checked {
            ActionKind::Check
        } else {
            ActionKind::Uncheck
        };
        let outcome = Self::ensure_actionable(backend, tab_id, locator, kind, opts, cancel)?;
        if !opts.trial {
            cancel.check()?;
            backend.dispatch_set_checked(&outcome.target, checked)?;
        }
        Ok(outcome)
    }

    /// Execute hover with actionability (`Attached`, `Visible`, `Stable`, `ReceivesEvents`).
    pub fn hover<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: &str,
        locator: &Locator,
        opts: &ActionOptions,
        cancel: &CancelToken,
    ) -> Result<ActionabilityOutcome, AutomationError> {
        let outcome =
            Self::ensure_actionable(backend, tab_id, locator, ActionKind::Hover, opts, cancel)?;
        if !opts.trial {
            cancel.check()?;
            backend.dispatch_hover(&outcome.target)?;
        }
        Ok(outcome)
    }

    /// Read text content after verifying `Attached` and strict single-match.
    pub fn text_content<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: &str,
        locator: &Locator,
        opts: &ActionOptions,
        cancel: &CancelToken,
    ) -> Result<Option<String>, AutomationError> {
        let outcome =
            Self::ensure_actionable(backend, tab_id, locator, ActionKind::ReadText, opts, cancel)?;
        backend.read_text_content(&outcome.target)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_deadline_and_step<B: PageBackend + ?Sized>(
        backend: &mut B,
        tab_id: &str,
        start: Instant,
        deadline: Instant,
        opts: &ActionOptions,
        kind: ActionKind,
        failing_check: Option<ActionabilityCheck>,
        last_reason: &str,
        cancel: &CancelToken,
    ) -> Result<bool, AutomationError> {
        cancel.check()?;
        let now = Instant::now();
        if now >= deadline {
            return Err(AutomationError::Timeout {
                operation: kind.label().to_owned(),
                failing_check,
                elapsed_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                last_reason: last_reason.to_owned(),
            });
        }
        backend.advance_frame(tab_id);
        if opts.poll_interval_ms > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let sleep_dur = remaining.min(Duration::from_millis(opts.poll_interval_ms));
            if !sleep_dur.is_zero() {
                std::thread::sleep(sleep_dur);
            }
        }
        cancel.check()?;
        Ok(true)
    }
}

// -----------------------------------------------------------------------------
// CEF 158 In-Process CDP Actionability Command Planner
// -----------------------------------------------------------------------------

/// Generates structured CEF 158 in-process CDP commands (dispatched via
/// `CefBrowserHost::SendDevToolsMessage` with zero open debug port) for each of
/// the 5 actionability checks, supporting flattened OOPIF `sessionId` targeting.
#[derive(Clone, Debug)]
pub struct CdpActionabilityPlanner;

impl CdpActionabilityPlanner {
    /// Produce the CDP command sequence verifying all required checks on `backend_node_id`
    /// inside an optional flattened OOPIF `session_id`.
    #[must_use]
    pub fn plan_checks(
        session_id: Option<&str>,
        backend_node_id: i64,
        kind: ActionKind,
        action_point: Option<(f64, f64)>,
    ) -> Vec<CdpCommand> {
        let make = |method: &str, params: Value| match session_id {
            Some(sid) => CdpCommand::on_session(sid, method, params),
            None => CdpCommand::main_target(method, params),
        };

        let mut cmds = Vec::new();
        for &check in kind.required_checks() {
            match check {
                ActionabilityCheck::Attached => {
                    cmds.push(make(
                        "DOM.describeNode",
                        json!({ "backendNodeId": backend_node_id, "depth": 0 }),
                    ));
                }
                ActionabilityCheck::Visible => {
                    cmds.push(make(
                        "DOM.getBoxModel",
                        json!({ "backendNodeId": backend_node_id }),
                    ));
                    cmds.push(make(
                        "CSS.getComputedStyleForNode",
                        json!({ "backendNodeId": backend_node_id }),
                    ));
                }
                ActionabilityCheck::Stable => {
                    // Two consecutive animation frames with identical bounding rect.
                    cmds.push(make(
                        "DOM.getBoxModel",
                        json!({ "backendNodeId": backend_node_id, "stabilitySample": 1 }),
                    ));
                    cmds.push(make(
                        "Runtime.evaluate",
                        json!({
                            "expression": "new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))",
                            "awaitPromise": true,
                        }),
                    ));
                    cmds.push(make(
                        "DOM.getBoxModel",
                        json!({ "backendNodeId": backend_node_id, "stabilitySample": 2 }),
                    ));
                }
                ActionabilityCheck::Enabled => {
                    cmds.push(make(
                        "Accessibility.getPartialAXTree",
                        json!({ "backendNodeId": backend_node_id, "fetchRelatives": false }),
                    ));
                }
                ActionabilityCheck::ReceivesEvents => {
                    let (x, y) = action_point.unwrap_or((0.0, 0.0));
                    cmds.push(make(
                        "DOM.getNodeForLocation",
                        json!({
                            "x": x.round() as i64,
                            "y": y.round() as i64,
                            "includeUserAgentShadowDOM": false,
                            "ignorePointerEventsNone": true,
                        }),
                    ));
                }
            }
        }
        cmds
    }
}

// -----------------------------------------------------------------------------
// Deterministic Headless FakePageBackend (Multi-Tab, OOPIF, Shadow DOM, Hooks)
// -----------------------------------------------------------------------------

/// Recorded committed action on [`FakePageBackend`] for strict test assertions
/// (proving 0 post-takeover side effects and 0 duplicate submissions).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedPageAction {
    pub tab_id: String,
    pub frame_id: String,
    pub node_id: String,
    pub document_revision: u64,
    pub kind: String,
    pub detail: String,
}

/// Frame descriptor inside a [`FakePage`], modeling main frames, same-origin
/// iframes, and cross-origin OOPIFs (`is_oopif = true`).
#[derive(Clone, Debug)]
pub struct FakeFrame {
    pub frame_id: String,
    pub parent_frame_id: Option<String>,
    /// The `<iframe>` host element node ID in the parent frame, if not the main frame.
    pub host_element_id: Option<String>,
    pub url: String,
    pub is_oopif: bool,
    pub cdp_session_id: Option<String>,
}

/// Occluding modal/overlay element inside a [`FakeFrame`] that intercepts pointer
/// hit-tests until `active_until_frame` is reached (`None` = permanently occluding).
#[derive(Clone, Debug)]
pub struct FakeOverlay {
    pub node_id: String,
    pub frame_id: String,
    pub bounding_box: BoundingBox,
    /// When `Some(n)`, overlay clears once `frame_tick >= n`. When `None`, permanently blocks.
    pub clears_at_frame: Option<u64>,
}

/// Scripted element inside [`FakePageBackend`] supporting animations, delayed
/// visibility/enablement, Shadow DOM placement, and parent/child hierarchy.
#[derive(Clone, Debug)]
pub struct FakeElement {
    pub node_id: String,
    pub frame_id: String,
    pub parent_node_id: Option<String>,
    pub tag: String,
    pub role: String,
    pub name: String,
    pub text: String,
    pub label: Option<String>,
    pub placeholder: Option<String>,
    pub test_id: Option<String>,
    pub value: Option<String>,
    pub id_attr: Option<String>,
    pub classes: Vec<String>,
    pub attributes: BTreeMap<String, String>,
    pub in_shadow_dom: bool,
    pub attached: bool,
    pub visibility: ComputedVisibility,
    pub bounding_box: BoundingBox,
    has_explicit_box: bool,
    /// Optional per-frame bounding box sequence (index = `frame_tick`). Once `frame_tick`
    /// exceeds the last entry, holds the final bounding box stably.
    pub box_schedule: Vec<BoundingBox>,
    /// If `Some(n)`, element is detached until `frame_tick >= n`.
    pub attach_at_frame: Option<u64>,
    /// If `Some(n)`, element has `display:none` until `frame_tick >= n`.
    pub visible_at_frame: Option<u64>,
    /// If `Some(n)`, element is disabled until `frame_tick >= n`.
    pub enable_at_frame: Option<u64>,
    pub disabled: bool,
    pub checked: Option<bool>,
    pub pressed: Option<bool>,
    pub expanded: Option<bool>,
    pub level: Option<u8>,
    /// Child frame ID if this element is an `<iframe>`.
    pub child_frame_id: Option<String>,
}

impl FakeElement {
    /// Construct a sensible default visible, enabled, attached element in `"main"`.
    #[must_use]
    pub fn new(
        node_id: impl Into<String>,
        tag: impl Into<String>,
        role: impl Into<String>,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            frame_id: "main".to_owned(),
            parent_node_id: None,
            tag: tag.into(),
            role: role.into().to_ascii_lowercase(),
            name: String::new(),
            text: String::new(),
            label: None,
            placeholder: None,
            test_id: None,
            value: None,
            id_attr: None,
            classes: Vec::new(),
            attributes: BTreeMap::new(),
            in_shadow_dom: false,
            attached: true,
            visibility: ComputedVisibility::default(),
            bounding_box: BoundingBox::new(20.0, 20.0, 120.0, 36.0),
            has_explicit_box: false,
            box_schedule: Vec::new(),
            attach_at_frame: None,
            visible_at_frame: None,
            enable_at_frame: None,
            disabled: false,
            checked: None,
            pressed: None,
            expanded: None,
            level: None,
            child_frame_id: None,
        }
    }

    #[must_use]
    pub fn in_frame(mut self, frame_id: impl Into<String>) -> Self {
        self.frame_id = frame_id.into();
        self
    }

    #[must_use]
    pub fn with_parent(mut self, parent_id: impl Into<String>) -> Self {
        self.parent_node_id = Some(parent_id.into());
        self
    }

    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        let s = name.into();
        if self.text.is_empty() {
            self.text = s.clone();
        }
        self.name = s;
        self
    }

    #[must_use]
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }

    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        let s = label.into();
        if self.name.is_empty() {
            self.name = s.clone();
        }
        self.label = Some(s);
        self
    }

    #[must_use]
    pub fn with_placeholder(mut self, ph: impl Into<String>) -> Self {
        self.placeholder = Some(ph.into());
        self
    }

    #[must_use]
    pub fn with_test_id(mut self, id: impl Into<String>) -> Self {
        let s = id.into();
        self.attributes.insert("data-testid".to_owned(), s.clone());
        self.test_id = Some(s);
        self
    }

    #[must_use]
    pub fn with_id_attr(mut self, id: impl Into<String>) -> Self {
        let s = id.into();
        self.attributes.insert("id".to_owned(), s.clone());
        self.id_attr = Some(s);
        self
    }

    #[must_use]
    pub fn with_class(mut self, class: impl Into<String>) -> Self {
        self.classes.push(class.into());
        self
    }

    #[must_use]
    pub fn with_attr(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.attributes.insert(k.into(), v.into());
        self
    }

    #[must_use]
    pub fn in_shadow_dom(mut self) -> Self {
        self.in_shadow_dom = true;
        self
    }

    #[must_use]
    pub fn with_box(mut self, bbox: BoundingBox) -> Self {
        self.bounding_box = bbox;
        self.has_explicit_box = true;
        self
    }

    #[must_use]
    pub fn with_box_schedule(mut self, schedule: Vec<BoundingBox>) -> Self {
        if let Some(first) = schedule.first().copied() {
            self.bounding_box = first;
        }
        self.has_explicit_box = true;
        self.box_schedule = schedule;
        self
    }

    #[must_use]
    pub fn with_disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    #[must_use]
    pub fn with_enable_at_frame(mut self, frame: u64) -> Self {
        self.disabled = true;
        self.enable_at_frame = Some(frame);
        self
    }

    #[must_use]
    pub fn with_visible_at_frame(mut self, frame: u64) -> Self {
        self.visibility.display_none = true;
        self.visible_at_frame = Some(frame);
        self
    }

    #[must_use]
    pub fn with_attach_at_frame(mut self, frame: u64) -> Self {
        self.attached = false;
        self.attach_at_frame = Some(frame);
        self
    }

    #[must_use]
    pub fn with_checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }

    #[must_use]
    pub fn with_child_frame(mut self, child_frame_id: impl Into<String>) -> Self {
        self.child_frame_id = Some(child_frame_id.into());
        self
    }

    fn effective_attached(&self, tick: u64) -> bool {
        match self.attach_at_frame {
            Some(at) => tick >= at,
            None => self.attached,
        }
    }

    fn effective_visibility(&self, tick: u64) -> ComputedVisibility {
        let mut v = self.visibility;
        if let Some(at) = self.visible_at_frame {
            v.display_none = tick < at;
        }
        v
    }

    fn effective_disabled(&self, tick: u64) -> bool {
        match self.enable_at_frame {
            Some(at) => tick < at,
            None => self.disabled,
        }
    }

    fn effective_box(&self, tick: u64) -> BoundingBox {
        if self.box_schedule.is_empty() {
            return self.bounding_box;
        }
        let idx = usize::try_from(tick)
            .unwrap_or(usize::MAX)
            .min(self.box_schedule.len() - 1);
        self.box_schedule[idx]
    }
}

/// Synchronous click side-effect hook installed on [`FakePageBackend`] for
/// deterministic testing of rerenders, popups, downloads, and API calls.
pub type ClickHook = Arc<dyn Fn(&mut FakePageBackend, &ActionTarget) + Send + Sync>;

/// Upstream mock response handler for non-route or `Continue`d requests.
pub type UpstreamResponder = Arc<dyn Fn(&NetworkRequest) -> NetworkResponse + Send + Sync>;

/// Single simulated tab inside [`FakePageBackend`].
pub struct FakePage {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub html: String,
    pub document_revision: u64,
    pub is_private: bool,
    pub profile_name: String,
    pub is_disposable_dev_profile: bool,
    pub frame_tick: u64,
    pub frames: BTreeMap<String, FakeFrame>,
    pub elements: Vec<FakeElement>,
    pub overlays: Vec<FakeOverlay>,
    pub routes: RouteRegistry,
    snapshots: BTreeMap<u64, AriaSnapshot>,
    next_sub_id: u64,
    subscribers: BTreeMap<EventSubscriptionId, VecDeque<PageEvent>>,
    event_log: Vec<PageEvent>,
    next_pending_route_id: u64,
    pending_routes: VecDeque<PendingRouteRequest>,
    inflight_routes: BTreeMap<u64, PendingRouteRequest>,
    next_request_seq: u64,
    eval_responses: BTreeMap<String, Value>,
    upstream: Option<UpstreamResponder>,
}

impl fmt::Debug for FakePage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakePage")
            .field("tab_id", &self.tab_id)
            .field("url", &self.url)
            .field("document_revision", &self.document_revision)
            .field("is_private", &self.is_private)
            .field("profile_name", &self.profile_name)
            .finish()
    }
}

impl FakePage {
    /// Construct a new simulated tab on the `"Main"` profile (not Private, not dev-eval).
    #[must_use]
    pub fn new(
        tab_id: impl Into<String>,
        url: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        let url_str = url.into();
        let mut frames = BTreeMap::new();
        frames.insert(
            "main".to_owned(),
            FakeFrame {
                frame_id: "main".to_owned(),
                parent_frame_id: None,
                host_element_id: None,
                url: url_str.clone(),
                is_oopif: false,
                cdp_session_id: None,
            },
        );
        Self {
            tab_id: tab_id.into(),
            url: url_str,
            title: title.into(),
            html: String::new(),
            document_revision: 1,
            is_private: false,
            profile_name: "Main".to_owned(),
            is_disposable_dev_profile: false,
            frame_tick: 0,
            frames,
            elements: Vec::new(),
            overlays: Vec::new(),
            routes: RouteRegistry::new(),
            snapshots: BTreeMap::new(),
            next_sub_id: 0,
            subscribers: BTreeMap::new(),
            event_log: Vec::new(),
            next_pending_route_id: 0,
            pending_routes: VecDeque::new(),
            inflight_routes: BTreeMap::new(),
            next_request_seq: 0,
            eval_responses: BTreeMap::new(),
            upstream: None,
        }
    }

    #[must_use]
    pub fn with_html(mut self, html: impl Into<String>) -> Self {
        self.html = html.into();
        self
    }

    #[must_use]
    pub fn as_private(mut self) -> Self {
        self.is_private = true;
        self.profile_name = "Private".to_owned();
        self.is_disposable_dev_profile = false;
        self
    }

    #[must_use]
    pub fn as_disposable_dev_profile(mut self, profile_name: impl Into<String>) -> Self {
        self.is_private = false;
        self.profile_name = profile_name.into();
        self.is_disposable_dev_profile = true;
        self
    }

    /// Add a child frame (same-origin or cross-origin OOPIF).
    pub fn add_frame(&mut self, frame: FakeFrame) {
        self.frames.insert(frame.frame_id.clone(), frame);
    }

    /// Add a DOM/AX element. Elements without an explicit `.with_box(...)` are
    /// automatically laid out in non-overlapping vertical block flow.
    pub fn add_element(&mut self, mut elem: FakeElement) {
        if !elem.has_explicit_box {
            let slot = self
                .elements
                .iter()
                .filter(|e| e.frame_id == elem.frame_id)
                .count() as f64;
            elem.bounding_box = BoundingBox::new(20.0, 20.0 + slot * 50.0, 160.0, 36.0);
        }
        self.elements.push(elem);
    }

    /// Add an occluding overlay/modal.
    pub fn add_overlay(&mut self, overlay: FakeOverlay) {
        self.overlays.push(overlay);
    }

    /// Register a deterministic result for `page:eval(script)`.
    pub fn set_eval_result(&mut self, script: impl Into<String>, value: Value) {
        self.eval_responses.insert(script.into(), value);
    }

    /// Set the upstream network responder used when no route intercepts or a route calls `continue`.
    pub fn set_upstream(&mut self, responder: UpstreamResponder) {
        self.upstream = Some(responder);
    }

    /// Push a [`PageEvent`] to all currently armed subscribers and the page event log.
    pub fn emit_event(&mut self, event: PageEvent) {
        self.event_log.push(event.clone());
        for queue in self.subscribers.values_mut() {
            queue.push_back(event.clone());
        }
    }

    /// Return all emitted events on this page.
    #[must_use]
    pub fn event_log(&self) -> &[PageEvent] {
        &self.event_log
    }

    /// Bump document revision (simulating rerender or navigation), invalidating previous `@eN` refs.
    pub fn bump_revision(&mut self) -> u64 {
        self.document_revision += 1;
        self.document_revision
    }

    /// Look up a mutable element by `node_id`.
    pub fn element_mut(&mut self, node_id: &str) -> Option<&mut FakeElement> {
        self.elements.iter_mut().find(|e| e.node_id == node_id)
    }

    /// Look up an immutable element by `node_id`.
    #[must_use]
    pub fn element(&self, node_id: &str) -> Option<&FakeElement> {
        self.elements.iter().find(|e| e.node_id == node_id)
    }

    fn build_snapshot(&mut self) -> AriaSnapshot {
        let mut nodes = Vec::new();
        let tick = self.frame_tick;
        for elem in &self.elements {
            if !elem.effective_attached(tick) {
                continue;
            }
            if elem.effective_visibility(tick).display_none {
                continue;
            }
            let depth = self.element_depth(&elem.node_id);
            nodes.push(SnapshotNode {
                ref_id: String::new(),
                node_id: elem.node_id.clone(),
                frame_id: elem.frame_id.clone(),
                role: elem.role.clone(),
                name: elem.name.clone(),
                value: elem.value.clone(),
                disabled: elem.effective_disabled(tick),
                checked: elem.checked,
                state: Default::default(),
                in_shadow_dom: elem.in_shadow_dom,
                depth,
            });
        }
        let snap = AriaSnapshot::new(
            self.tab_id.clone(),
            self.url.clone(),
            self.title.clone(),
            self.document_revision,
            nodes,
        );
        self.snapshots.insert(self.document_revision, snap.clone());
        snap
    }

    fn element_depth(&self, node_id: &str) -> usize {
        let mut depth = 0usize;
        let mut cur = self
            .elements
            .iter()
            .find(|e| e.node_id == node_id)
            .and_then(|e| e.parent_node_id.as_deref());
        while let Some(parent_id) = cur {
            depth += 1;
            if depth > 32 {
                break;
            }
            cur = self
                .elements
                .iter()
                .find(|e| e.node_id == parent_id)
                .and_then(|e| e.parent_node_id.as_deref());
        }
        depth
    }

    fn is_descendant_of(&self, frame_id: &str, ancestor_id: &str, candidate_id: &str) -> bool {
        if ancestor_id == candidate_id {
            return true;
        }
        let mut cur = self
            .elements
            .iter()
            .find(|e| e.frame_id == frame_id && e.node_id == candidate_id)
            .and_then(|e| e.parent_node_id.as_deref());
        let mut hops = 0usize;
        while let Some(pid) = cur {
            if pid == ancestor_id {
                return true;
            }
            hops += 1;
            if hops > 64 {
                break;
            }
            cur = self
                .elements
                .iter()
                .find(|e| e.frame_id == frame_id && e.node_id == pid)
                .and_then(|e| e.parent_node_id.as_deref());
        }
        false
    }

    fn make_probe(&self, elem: &FakeElement) -> ElementProbe {
        let tick = self.frame_tick;
        let ref_id = self
            .snapshots
            .get(&self.document_revision)
            .and_then(|s| s.nodes.iter().find(|n| n.node_id == elem.node_id))
            .map(|n| n.ref_id.clone());
        let frame_url = self.frames.get(&elem.frame_id).map(|f| f.url.clone());
        ElementProbe {
            node_id: elem.node_id.clone(),
            frame_id: elem.frame_id.clone(),
            frame_url,
            document_revision: self.document_revision,
            ref_id,
            role: elem.role.clone(),
            name: elem.name.clone(),
            tag: elem.tag.clone(),
            text: elem.text.clone(),
            value: elem.value.clone(),
            in_shadow_dom: elem.in_shadow_dom,
            attached: elem.effective_attached(tick),
            bounding_box: Some(elem.effective_box(tick)),
            visibility: elem.effective_visibility(tick),
            disabled: elem.effective_disabled(tick),
            checked: elem.checked,
        }
    }

    fn resolve_in_frame(
        &self,
        frame_id: &str,
        segments: &[LocatorSegment],
        scope_ancestors: Option<&[String]>,
    ) -> Result<Vec<String>, AutomationError> {
        let mut current_scope: Option<Vec<String>> = scope_ancestors.map(<[String]>::to_vec);

        for seg in segments {
            let mut matched = self.match_segment_atom(frame_id, seg, current_scope.as_deref())?;

            // Apply `.filter(...)` predicates in order.
            for filter in &seg.filters {
                matched = self.apply_filter(frame_id, matched, filter)?;
            }

            // Apply `.nth()` / `.first()` / `.last()`.
            if let Some(nth) = seg.nth {
                matched = nth.select(matched);
            }

            current_scope = Some(matched);
        }

        Ok(current_scope.unwrap_or_default())
    }

    fn match_segment_atom(
        &self,
        frame_id: &str,
        seg: &LocatorSegment,
        ancestors: Option<&[String]>,
    ) -> Result<Vec<String>, AutomationError> {
        let tick = self.frame_tick;

        // Compact snapshot refs (`@e14`) validate against the captured document revision!
        if let SelectorAtom::SnapshotRef {
            ref_id,
            bound_revision,
        } = &seg.atom
        {
            let canonical = normalize_snapshot_ref(ref_id)?;
            if let Some(expected_rev) = bound_revision
                && *expected_rev != self.document_revision
            {
                return Err(AutomationError::StaleSnapshotRef {
                    ref_id: canonical,
                    expected_revision: *expected_rev,
                    current_revision: self.document_revision,
                });
            }
            if let Some(current_snap) = self.snapshots.get(&self.document_revision) {
                let node = current_snap.resolve_ref(&canonical, self.document_revision)?;
                return Ok(vec![node.node_id.clone()]);
            }
            // No snapshot at current revision: check if an older snapshot contained this ref.
            if let Some((&old_rev, _)) = self
                .snapshots
                .iter()
                .rev()
                .find(|(_, snap)| snap.ref_index.contains_key(&canonical))
            {
                return Err(AutomationError::StaleSnapshotRef {
                    ref_id: canonical,
                    expected_revision: old_rev,
                    current_revision: self.document_revision,
                });
            }
            return Ok(Vec::new());
        }

        let mut results = Vec::new();
        for elem in &self.elements {
            if elem.frame_id != frame_id {
                continue;
            }
            if !elem.effective_attached(tick) {
                continue;
            }
            if elem.in_shadow_dom && !seg.pierce_shadow_dom {
                continue;
            }
            if let Some(anc) = ancestors
                && !anc
                    .iter()
                    .any(|a| self.is_descendant_of(frame_id, a, &elem.node_id))
            {
                continue;
            }

            let ok = match &seg.atom {
                SelectorAtom::Role {
                    role,
                    name,
                    exact,
                    checked,
                    disabled,
                    pressed,
                    expanded,
                    level,
                } => {
                    elem.role.eq_ignore_ascii_case(role)
                        && name
                            .as_deref()
                            .is_none_or(|n| text_matches(&elem.name, n, *exact))
                        && checked.is_none_or(|c| elem.checked == Some(c))
                        && disabled.is_none_or(|d| elem.effective_disabled(tick) == d)
                        && pressed.is_none_or(|p| elem.pressed == Some(p))
                        && expanded.is_none_or(|e| elem.expanded == Some(e))
                        && level.is_none_or(|l| elem.level == Some(l))
                }
                SelectorAtom::Text { text, exact } => {
                    text_matches(&elem.text, text, *exact) || text_matches(&elem.name, text, *exact)
                }
                SelectorAtom::Label { text, exact } => elem
                    .label
                    .as_deref()
                    .is_some_and(|l| text_matches(l, text, *exact)),
                SelectorAtom::Placeholder { text, exact } => elem
                    .placeholder
                    .as_deref()
                    .is_some_and(|p| text_matches(p, text, *exact)),
                SelectorAtom::TestId { id } => elem.test_id.as_deref() == Some(id.as_str()),
                SelectorAtom::Css { selector } => {
                    self.matches_css_selector(frame_id, elem, selector)
                }
                SelectorAtom::SnapshotRef { .. } => unreachable!(),
            };

            if ok {
                results.push(elem.node_id.clone());
            }
        }
        Ok(results)
    }

    fn apply_filter(
        &self,
        frame_id: &str,
        candidates: Vec<String>,
        filter: &LocatorFilter,
    ) -> Result<Vec<String>, AutomationError> {
        let mut out = Vec::new();
        for node_id in candidates {
            let Some(elem) = self
                .elements
                .iter()
                .find(|e| e.frame_id == frame_id && e.node_id == node_id)
            else {
                continue;
            };
            let subtree_text = self.collect_subtree_text(frame_id, &node_id);

            if let Some(matcher) = &filter.has_text
                && !matcher.matches(&subtree_text)?
                && !matcher.matches(&elem.name)?
            {
                continue;
            }
            if let Some(matcher) = &filter.has_not_text
                && (matcher.matches(&subtree_text)? || matcher.matches(&elem.name)?)
            {
                continue;
            }
            if let Some(sub_loc) = &filter.has_locator {
                let sub_matches = self.resolve_in_frame(
                    frame_id,
                    &sub_loc.segments,
                    Some(std::slice::from_ref(&node_id)),
                )?;
                if sub_matches.is_empty() {
                    continue;
                }
            }
            if let Some(sub_loc) = &filter.has_not_locator {
                let sub_matches = self.resolve_in_frame(
                    frame_id,
                    &sub_loc.segments,
                    Some(std::slice::from_ref(&node_id)),
                )?;
                if !sub_matches.is_empty() {
                    continue;
                }
            }
            out.push(node_id);
        }
        Ok(out)
    }

    fn collect_subtree_text(&self, frame_id: &str, root_id: &str) -> String {
        let mut parts = Vec::new();
        for elem in &self.elements {
            if elem.frame_id == frame_id
                && self.is_descendant_of(frame_id, root_id, &elem.node_id)
                && !elem.text.is_empty()
            {
                parts.push(elem.text.as_str());
            }
        }
        parts.join(" ")
    }

    fn matches_css_selector(&self, frame_id: &str, elem: &FakeElement, selector: &str) -> bool {
        // Support comma-separated selector lists and whitespace descendant combinators.
        selector.split(',').any(|branch| {
            let parts: Vec<&str> = branch.split_whitespace().collect();
            if parts.is_empty() {
                return false;
            }
            let Some((&last, ancestors)) = parts.split_last() else {
                return false;
            };
            if !matches_simple_css(elem, last) {
                return false;
            }
            if ancestors.is_empty() {
                return true;
            }
            // Walk ancestor chain upward matching remaining simple selectors right-to-left.
            let mut anc_idx = ancestors.len();
            let mut cur_parent = elem.parent_node_id.as_deref();
            while anc_idx > 0 {
                let Some(pid) = cur_parent else {
                    return false;
                };
                let Some(parent_elem) = self
                    .elements
                    .iter()
                    .find(|e| e.frame_id == frame_id && e.node_id == pid)
                else {
                    return false;
                };
                if matches_simple_css(parent_elem, ancestors[anc_idx - 1]) {
                    anc_idx -= 1;
                }
                cur_parent = parent_elem.parent_node_id.as_deref();
            }
            true
        })
    }

    fn resolve_locator_impl(
        &self,
        locator: &Locator,
    ) -> Result<Vec<ElementProbe>, AutomationError> {
        let mut current_frame_id = "main".to_owned();

        // Traverse any `.frame_locator(...)` hops (including cross-origin OOPIFs).
        for frame_loc in &locator.frame_chain {
            let matches = self.resolve_in_frame(&current_frame_id, &frame_loc.segments, None)?;
            let frame_host_id = match matches.len() {
                0 => {
                    return Err(AutomationError::UnknownFrame(format!(
                        "frame selector '{frame_loc}' matched 0 iframes in frame '{current_frame_id}'"
                    )));
                }
                1 => matches[0].clone(),
                _ => {
                    let candidates = matches
                        .iter()
                        .filter_map(|id| self.element(id))
                        .map(|e| self.make_probe(e).to_candidate_summary())
                        .collect();
                    return Err(AutomationError::AmbiguousMatch {
                        locator: frame_loc.to_string(),
                        candidates,
                    });
                }
            };

            let next_frame_id = self
                .element(&frame_host_id)
                .and_then(|e| e.child_frame_id.clone())
                .or_else(|| {
                    self.frames
                        .values()
                        .find(|f| f.host_element_id.as_deref() == Some(frame_host_id.as_str()))
                        .map(|f| f.frame_id.clone())
                })
                .ok_or_else(|| {
                    AutomationError::UnknownFrame(format!(
                        "element '{frame_host_id}' has no attached child frame"
                    ))
                })?;
            current_frame_id = next_frame_id;
        }

        let matched_ids = self.resolve_in_frame(&current_frame_id, &locator.segments, None)?;
        let mut probes = Vec::with_capacity(matched_ids.len());
        for id in matched_ids {
            if let Some(elem) = self
                .elements
                .iter()
                .find(|e| e.frame_id == current_frame_id && e.node_id == id)
            {
                probes.push(self.make_probe(elem));
            }
        }
        Ok(probes)
    }
}

/// Match a simple CSS selector compound (`tag`, `#id`, `.class`, `[attr="val"]`, `[attr]`).
fn matches_simple_css(elem: &FakeElement, compound: &str) -> bool {
    let mut rest = compound.trim();
    if rest.is_empty() || rest == "*" {
        return true;
    }

    // Extract `[attr=...]` tokens first.
    let mut attr_checks: Vec<(String, Option<String>)> = Vec::new();
    let mut base = String::new();
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end] != b']' {
                end += 1;
            }
            let inner = &rest[start..end];
            if let Some((k, v)) = inner.split_once('=') {
                let cleaned = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                attr_checks.push((k.trim().to_owned(), Some(cleaned)));
            } else {
                attr_checks.push((inner.trim().to_owned(), None));
            }
            i = (end + 1).min(bytes.len());
        } else {
            base.push(bytes[i] as char);
            i += 1;
        }
    }

    rest = base.as_str();
    let mut tag_part = String::new();
    let mut id_part: Option<String> = None;
    let mut class_parts: Vec<String> = Vec::new();
    let mut mode = 0u8; // 0 = tag, 1 = id, 2 = class
    let mut buf = String::new();

    let flush = |mode: u8,
                 buf: &mut String,
                 tag_part: &mut String,
                 id_part: &mut Option<String>,
                 class_parts: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        match mode {
            0 => *tag_part = std::mem::take(buf),
            1 => *id_part = Some(std::mem::take(buf)),
            2 => class_parts.push(std::mem::take(buf)),
            _ => buf.clear(),
        }
    };

    for ch in rest.chars() {
        match ch {
            '#' => {
                flush(
                    mode,
                    &mut buf,
                    &mut tag_part,
                    &mut id_part,
                    &mut class_parts,
                );
                mode = 1;
            }
            '.' => {
                flush(
                    mode,
                    &mut buf,
                    &mut tag_part,
                    &mut id_part,
                    &mut class_parts,
                );
                mode = 2;
            }
            _ => buf.push(ch),
        }
    }
    flush(
        mode,
        &mut buf,
        &mut tag_part,
        &mut id_part,
        &mut class_parts,
    );

    if !tag_part.is_empty() && !elem.tag.eq_ignore_ascii_case(&tag_part) {
        return false;
    }
    if let Some(expected_id) = id_part
        && elem.id_attr.as_deref() != Some(expected_id.as_str())
    {
        return false;
    }
    for cls in &class_parts {
        if !elem.classes.iter().any(|c| c == cls) {
            return false;
        }
    }
    for (k, expected_val) in &attr_checks {
        let actual = elem.attributes.get(k).map(String::as_str).or_else(|| {
            if k == "name" {
                Some(elem.name.as_str())
            } else if k == "id" {
                elem.id_attr.as_deref()
            } else if k == "data-testid" {
                elem.test_id.as_deref()
            } else if k == "placeholder" {
                elem.placeholder.as_deref()
            } else {
                None
            }
        });
        match (actual, expected_val) {
            (Some(a), Some(exp)) if a == exp => {}
            (Some(_), None) => {}
            _ => return false,
        }
    }
    true
}

/// Multi-tab deterministic fake browser/page backend implementing [`PageBackend`].
pub struct FakePageBackend {
    pages: BTreeMap<String, FakePage>,
    current_tab: Option<String>,
    next_tab_seq: u64,
    click_hooks: BTreeMap<(String, String), ClickHook>,
    recorded_actions: Vec<RecordedPageAction>,
}

impl Default for FakePageBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakePageBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
            current_tab: None,
            next_tab_seq: 0,
            click_hooks: BTreeMap::new(),
            recorded_actions: Vec::new(),
        }
    }

    /// Create a backend pre-seeded with a single tab (`tab_id`, `url`, `title`).
    #[must_use]
    pub fn with_page(page: FakePage) -> Self {
        let mut backend = Self::new();
        backend.insert_page(page, true);
        backend
    }

    /// Insert or replace a [`FakePage`] tab.
    pub fn insert_page(&mut self, page: FakePage, make_current: bool) {
        let tid = page.tab_id.clone();
        self.pages.insert(tid.clone(), page);
        if make_current || self.current_tab.is_none() {
            self.current_tab = Some(tid);
        }
    }

    #[must_use]
    pub fn page(&self, tab_id: &str) -> Option<&FakePage> {
        self.pages.get(tab_id)
    }

    pub fn page_mut(&mut self, tab_id: &str) -> Option<&mut FakePage> {
        self.pages.get_mut(tab_id)
    }

    /// Register a synchronous side-effect hook triggered when `node_id` in `tab_id` is clicked.
    pub fn on_click(
        &mut self,
        tab_id: impl Into<String>,
        node_id: impl Into<String>,
        hook: ClickHook,
    ) {
        self.click_hooks
            .insert((tab_id.into(), node_id.into()), hook);
    }

    /// Return all committed actions recorded across tabs.
    #[must_use]
    pub fn recorded_actions(&self) -> &[RecordedPageAction] {
        &self.recorded_actions
    }

    /// Spawn a popup page opened by `opener_tab_id`, inserting it into the backend
    /// and synchronously emitting [`PageEvent::Popup`] on the opener tab.
    pub fn spawn_popup(&mut self, opener_tab_id: &str, popup_page: FakePage) {
        let event = PageEvent::Popup(PopupEvent {
            popup_tab_id: popup_page.tab_id.clone(),
            opener_tab_id: opener_tab_id.to_owned(),
            url: popup_page.url.clone(),
            title: popup_page.title.clone(),
            timestamp_ms: 0,
        });
        self.pages.insert(popup_page.tab_id.clone(), popup_page);
        if let Some(opener) = self.pages.get_mut(opener_tab_id) {
            opener.emit_event(event);
        }
    }

    /// Emit a download event synchronously on `tab_id`.
    pub fn emit_download(&mut self, tab_id: &str, download: DownloadEvent) {
        if let Some(page) = self.pages.get_mut(tab_id) {
            page.emit_event(PageEvent::Download(download));
        }
    }

    /// Emit a console event synchronously on `tab_id`.
    pub fn emit_console(&mut self, tab_id: &str, console: ConsoleEvent) {
        if let Some(page) = self.pages.get_mut(tab_id) {
            page.emit_event(PageEvent::Console(console));
        }
    }

    /// Emit a pageerror event synchronously on `tab_id`.
    pub fn emit_pageerror(&mut self, tab_id: &str, err: PageErrorEvent) {
        if let Some(page) = self.pages.get_mut(tab_id) {
            page.emit_event(PageEvent::Pageerror(err));
        }
    }

    /// Emit a dialog event synchronously on `tab_id`.
    pub fn emit_dialog(&mut self, tab_id: &str, dialog: DialogEvent) {
        if let Some(page) = self.pages.get_mut(tab_id) {
            page.emit_event(PageEvent::Dialog(dialog));
        }
    }

    fn verify_revision(&self, target: &ActionTarget) -> Result<(), AutomationError> {
        let page = self
            .pages
            .get(&target.tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(target.tab_id.clone()))?;
        if page.document_revision != target.document_revision {
            return Err(AutomationError::StaleDocument {
                expected_revision: target.document_revision,
                current_revision: page.document_revision,
            });
        }
        Ok(())
    }
}

impl PageBackend for FakePageBackend {
    fn current_tab_id(&self) -> Option<String> {
        self.current_tab.clone()
    }

    fn tab_meta(&self, tab_id: &str) -> Result<TabMeta, AutomationError> {
        let page = self
            .pages
            .get(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        Ok(TabMeta {
            tab_id: page.tab_id.clone(),
            url: page.url.clone(),
            title: page.title.clone(),
            document_revision: page.document_revision,
            is_private: page.is_private,
            profile_name: page.profile_name.clone(),
            is_disposable_dev_profile: page.is_disposable_dev_profile,
        })
    }

    fn open_tab(&mut self, url: &str) -> Result<String, AutomationError> {
        self.next_tab_seq += 1;
        let tab_id = format!("tab_{}", self.next_tab_seq);
        let mut page = FakePage::new(tab_id.clone(), url, format!("Page: {url}"));
        page.html = format!(
            "<!doctype html><html><head><title>Page: {url}</title></head><body><main><h1>{url}</h1></main></body></html>"
        );
        self.pages.insert(tab_id.clone(), page);
        self.current_tab = Some(tab_id.clone());
        Ok(tab_id)
    }

    fn goto(&mut self, tab_id: &str, url: &str) -> Result<NavigationResult, AutomationError> {
        let page = self
            .pages
            .get_mut(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        page.url = url.to_owned();
        if let Some(main) = page.frames.get_mut("main") {
            main.url = url.to_owned();
        }
        let rev = page.bump_revision();
        let title = page.title.clone();
        page.emit_event(PageEvent::Navigation(crate::network::NavigationEvent {
            tab_id: tab_id.to_owned(),
            url: url.to_owned(),
            title: title.clone(),
            document_revision: rev,
            http_status: Some(200),
            timestamp_ms: 0,
        }));
        Ok(NavigationResult {
            tab_id: tab_id.to_owned(),
            url: url.to_owned(),
            title,
            document_revision: rev,
            http_status: 200,
        })
    }

    fn page_html(&self, tab_id: &str) -> Result<String, AutomationError> {
        let page = self
            .pages
            .get(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        Ok(page.html.clone())
    }

    fn snapshot(&mut self, tab_id: &str) -> Result<AriaSnapshot, AutomationError> {
        let page = self
            .pages
            .get_mut(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        Ok(page.build_snapshot())
    }

    fn resolve_locator(
        &mut self,
        tab_id: &str,
        locator: &Locator,
    ) -> Result<Vec<ElementProbe>, AutomationError> {
        let page = self
            .pages
            .get(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        page.resolve_locator_impl(locator)
    }

    fn advance_frame(&mut self, tab_id: &str) {
        if let Some(page) = self.pages.get_mut(tab_id) {
            page.frame_tick += 1;
        }
    }

    fn hit_test(&self, tab_id: &str, frame_id: &str, x: f64, y: f64) -> Option<String> {
        let page = self.pages.get(tab_id)?;
        let tick = page.frame_tick;

        // Active overlays/modals sit above page elements.
        for overlay in page.overlays.iter().rev() {
            if overlay.frame_id != frame_id {
                continue;
            }
            let active = overlay.clears_at_frame.is_none_or(|clear| tick < clear);
            if active && overlay.bounding_box.contains_point(x, y) {
                return Some(overlay.node_id.clone());
            }
        }

        // Otherwise check elements in reverse paint order (later DOM children on top).
        for elem in page.elements.iter().rev() {
            if elem.frame_id != frame_id || !elem.effective_attached(tick) {
                continue;
            }
            let bbox = elem.effective_box(tick);
            if elem
                .effective_visibility(tick)
                .check_visible(Some(bbox))
                .is_err()
            {
                continue;
            }
            if bbox.contains_point(x, y) {
                return Some(elem.node_id.clone());
            }
        }
        None
    }

    fn is_descendant_or_self(
        &self,
        tab_id: &str,
        frame_id: &str,
        ancestor_id: &str,
        candidate_id: &str,
    ) -> bool {
        self.pages
            .get(tab_id)
            .is_some_and(|p| p.is_descendant_of(frame_id, ancestor_id, candidate_id))
    }

    fn dispatch_click(&mut self, target: &ActionTarget) -> Result<(), AutomationError> {
        self.verify_revision(target)?;
        self.recorded_actions.push(RecordedPageAction {
            tab_id: target.tab_id.clone(),
            frame_id: target.frame_id.clone(),
            node_id: target.node_id.clone(),
            document_revision: target.document_revision,
            kind: "click".to_owned(),
            detail: target.locator_summary.clone(),
        });
        if let Some(hook) = self
            .click_hooks
            .get(&(target.tab_id.clone(), target.node_id.clone()))
            .cloned()
        {
            hook(self, target);
        }
        Ok(())
    }

    fn dispatch_fill(&mut self, target: &ActionTarget, value: &str) -> Result<(), AutomationError> {
        self.verify_revision(target)?;
        let page = self
            .pages
            .get_mut(&target.tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(target.tab_id.clone()))?;
        let elem = page
            .elements
            .iter_mut()
            .find(|e| e.frame_id == target.frame_id && e.node_id == target.node_id)
            .ok_or_else(|| AutomationError::NotFound {
                locator: target.locator_summary.clone(),
            })?;
        elem.value = Some(value.to_owned());
        self.recorded_actions.push(RecordedPageAction {
            tab_id: target.tab_id.clone(),
            frame_id: target.frame_id.clone(),
            node_id: target.node_id.clone(),
            document_revision: target.document_revision,
            kind: "fill".to_owned(),
            detail: value.to_owned(),
        });
        Ok(())
    }

    fn dispatch_type(&mut self, target: &ActionTarget, text: &str) -> Result<(), AutomationError> {
        self.verify_revision(target)?;
        let page = self
            .pages
            .get_mut(&target.tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(target.tab_id.clone()))?;
        let elem = page
            .elements
            .iter_mut()
            .find(|e| e.frame_id == target.frame_id && e.node_id == target.node_id)
            .ok_or_else(|| AutomationError::NotFound {
                locator: target.locator_summary.clone(),
            })?;
        let mut cur = elem.value.clone().unwrap_or_default();
        cur.push_str(text);
        elem.value = Some(cur);
        self.recorded_actions.push(RecordedPageAction {
            tab_id: target.tab_id.clone(),
            frame_id: target.frame_id.clone(),
            node_id: target.node_id.clone(),
            document_revision: target.document_revision,
            kind: "type".to_owned(),
            detail: text.to_owned(),
        });
        Ok(())
    }

    fn dispatch_press(&mut self, target: &ActionTarget, key: &str) -> Result<(), AutomationError> {
        self.verify_revision(target)?;
        self.recorded_actions.push(RecordedPageAction {
            tab_id: target.tab_id.clone(),
            frame_id: target.frame_id.clone(),
            node_id: target.node_id.clone(),
            document_revision: target.document_revision,
            kind: "press".to_owned(),
            detail: key.to_owned(),
        });
        Ok(())
    }

    fn dispatch_set_checked(
        &mut self,
        target: &ActionTarget,
        checked: bool,
    ) -> Result<(), AutomationError> {
        self.verify_revision(target)?;
        let page = self
            .pages
            .get_mut(&target.tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(target.tab_id.clone()))?;
        let elem = page
            .elements
            .iter_mut()
            .find(|e| e.frame_id == target.frame_id && e.node_id == target.node_id)
            .ok_or_else(|| AutomationError::NotFound {
                locator: target.locator_summary.clone(),
            })?;
        elem.checked = Some(checked);
        self.recorded_actions.push(RecordedPageAction {
            tab_id: target.tab_id.clone(),
            frame_id: target.frame_id.clone(),
            node_id: target.node_id.clone(),
            document_revision: target.document_revision,
            kind: if checked { "check" } else { "uncheck" }.to_owned(),
            detail: target.locator_summary.clone(),
        });
        Ok(())
    }

    fn dispatch_hover(&mut self, target: &ActionTarget) -> Result<(), AutomationError> {
        self.verify_revision(target)?;
        self.recorded_actions.push(RecordedPageAction {
            tab_id: target.tab_id.clone(),
            frame_id: target.frame_id.clone(),
            node_id: target.node_id.clone(),
            document_revision: target.document_revision,
            kind: "hover".to_owned(),
            detail: target.locator_summary.clone(),
        });
        Ok(())
    }

    fn dispatch_focus(&mut self, target: &ActionTarget) -> Result<(), AutomationError> {
        self.verify_revision(target)?;
        self.recorded_actions.push(RecordedPageAction {
            tab_id: target.tab_id.clone(),
            frame_id: target.frame_id.clone(),
            node_id: target.node_id.clone(),
            document_revision: target.document_revision,
            kind: "focus".to_owned(),
            detail: target.locator_summary.clone(),
        });
        Ok(())
    }

    fn read_text_content(&self, target: &ActionTarget) -> Result<Option<String>, AutomationError> {
        self.verify_revision(target)?;
        let page = self
            .pages
            .get(&target.tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(target.tab_id.clone()))?;
        let elem = page
            .elements
            .iter()
            .find(|e| e.frame_id == target.frame_id && e.node_id == target.node_id)
            .ok_or_else(|| AutomationError::NotFound {
                locator: target.locator_summary.clone(),
            })?;
        Ok(Some(
            elem.value.clone().unwrap_or_else(|| elem.text.clone()),
        ))
    }

    fn capture_screenshot(
        &mut self,
        tab_id: &str,
        opts: &ScreenshotOptions,
    ) -> Result<ScreenshotArtifact, AutomationError> {
        let page = self
            .pages
            .get(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        let payload = format!(
            "FAKE_PNG|tab={}|rev={}|url={}|full={}",
            page.tab_id, page.document_revision, page.url, opts.full_page
        )
        .into_bytes();
        let digest = Sha256::digest(&payload);
        let sha256 = hex::encode(digest);
        let bytes_len = payload.len();
        Ok(ScreenshotArtifact {
            mime_type: if opts.format.eq_ignore_ascii_case("jpeg") {
                "image/jpeg".to_owned()
            } else {
                "image/png".to_owned()
            },
            width: 1280,
            height: if opts.full_page { 2400 } else { 800 },
            bytes: payload,
            bytes_len,
            sha256,
            path: opts.path.clone(),
        })
    }

    fn eval_js(&mut self, tab_id: &str, script: &str) -> Result<Value, AutomationError> {
        let page = self
            .pages
            .get(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        if let Some(preset) = page.eval_responses.get(script) {
            return Ok(preset.clone());
        }
        Ok(json!({
            "evaluated": script,
            "url": page.url,
            "title": page.title,
            "document_revision": page.document_revision,
        }))
    }

    fn subscribe_events(&mut self, tab_id: &str) -> Result<EventSubscriptionId, AutomationError> {
        let page = self
            .pages
            .get_mut(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        page.next_sub_id += 1;
        let id = EventSubscriptionId(page.next_sub_id);
        page.subscribers.insert(id, VecDeque::new());
        Ok(id)
    }

    fn unsubscribe_events(&mut self, tab_id: &str, sub_id: EventSubscriptionId) {
        if let Some(page) = self.pages.get_mut(tab_id) {
            page.subscribers.remove(&sub_id);
        }
    }

    fn poll_events(&mut self, tab_id: &str, sub_id: EventSubscriptionId) -> Vec<PageEvent> {
        let Some(page) = self.pages.get_mut(tab_id) else {
            return Vec::new();
        };
        let Some(queue) = page.subscribers.get_mut(&sub_id) else {
            return Vec::new();
        };
        queue.drain(..).collect()
    }

    fn add_route(
        &mut self,
        tab_id: &str,
        pattern: UrlPattern,
        handler: RouteHandler,
    ) -> Result<RouteId, AutomationError> {
        let page = self
            .pages
            .get_mut(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        Ok(page.routes.add_route(pattern, handler))
    }

    fn remove_route(&mut self, tab_id: &str, route_id: RouteId) -> bool {
        self.pages
            .get_mut(tab_id)
            .is_some_and(|p| p.routes.remove_route(route_id))
    }

    fn dispatch_network_request(
        &mut self,
        tab_id: &str,
        mut request: NetworkRequest,
    ) -> Result<Option<NetworkResponse>, AutomationError> {
        let page = self
            .pages
            .get_mut(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        if request.request_id.is_empty() {
            page.next_request_seq += 1;
            request.request_id = format!("req_{}", page.next_request_seq);
        }

        page.emit_event(PageEvent::Request(RequestEvent {
            request_id: request.request_id.clone(),
            method: request.method.clone(),
            url: request.url.clone(),
            headers: request.headers.clone(),
            resource_type: request.resource_type.clone(),
            timestamp_ms: request.timestamp_ms,
        }));

        let matched = page
            .routes
            .match_route(&request.url)
            .map(|r| (r.id, r.handler.clone()));

        match matched {
            Some((route_id, RouteHandler::HostManaged)) => {
                page.next_pending_route_id += 1;
                let pending_id = page.next_pending_route_id;
                page.pending_routes.push_back(PendingRouteRequest {
                    pending_id,
                    route_id,
                    request,
                });
                Ok(None)
            }
            Some((_, RouteHandler::Static(action))) => {
                let upstream = page.upstream.clone();
                let (_eff_req, resp) = resolve_route_action(&request, action, |r| {
                    default_upstream_response(upstream.as_ref(), r)
                });
                emit_response_event(page, &resp);
                Ok(Some(resp))
            }
            Some((_, RouteHandler::Callback(cb))) => {
                let action = cb(&request);
                let upstream = page.upstream.clone();
                let (_eff_req, resp) = resolve_route_action(&request, action, |r| {
                    default_upstream_response(upstream.as_ref(), r)
                });
                emit_response_event(page, &resp);
                Ok(Some(resp))
            }
            None => {
                let resp = default_upstream_response(page.upstream.as_ref(), &request);
                emit_response_event(page, &resp);
                Ok(Some(resp))
            }
        }
    }

    fn pop_pending_route(&mut self, tab_id: &str) -> Option<PendingRouteRequest> {
        let page = self.pages.get_mut(tab_id)?;
        let pending = page.pending_routes.pop_front()?;
        page.inflight_routes
            .insert(pending.pending_id, pending.clone());
        Some(pending)
    }

    fn complete_pending_route(
        &mut self,
        tab_id: &str,
        pending_id: u64,
        action: RouteAction,
    ) -> Result<NetworkResponse, AutomationError> {
        let page = self
            .pages
            .get_mut(tab_id)
            .ok_or_else(|| AutomationError::UnknownTab(tab_id.to_owned()))?;
        let pending = page.inflight_routes.remove(&pending_id).ok_or_else(|| {
            AutomationError::Unsupported(format!("unknown pending route request {pending_id}"))
        })?;
        let upstream = page.upstream.clone();
        let (_eff_req, resp) = resolve_route_action(&pending.request, action, |r| {
            default_upstream_response(upstream.as_ref(), r)
        });
        emit_response_event(page, &resp);
        Ok(resp)
    }
}

fn default_upstream_response(
    upstream: Option<&UpstreamResponder>,
    req: &NetworkRequest,
) -> NetworkResponse {
    if let Some(cb) = upstream {
        cb(req)
    } else {
        NetworkResponse {
            request_id: req.request_id.clone(),
            url: req.url.clone(),
            status: 200,
            headers: BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())]),
            body: br#"{"ok":true}"#.to_vec(),
            timing_ms: 5,
            from_route: false,
            aborted_reason: None,
            timestamp_ms: req.timestamp_ms,
        }
    }
}

fn emit_response_event(page: &mut FakePage, resp: &NetworkResponse) {
    page.emit_event(PageEvent::Response(ResponseEvent {
        request_id: resp.request_id.clone(),
        url: resp.url.clone(),
        status: resp.status,
        headers: resp.headers.clone(),
        body: resp.body_text(),
        timing_ms: resp.timing_ms,
        from_route: resp.from_route,
        aborted_reason: resp.aborted_reason.clone(),
        timestamp_ms: resp.timestamp_ms,
    }));
}

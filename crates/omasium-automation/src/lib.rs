//! Playwright-grade browser automation engine and sandboxed Lua 5.4 workflow
//! runtime for Omasium (`crates/omasium-automation`, Phase 9: `BWB-1595`,
//! `BWB-1596`, `BWB-1597`, `BWB-1599`).
//!
//! Drives all three automation layers defined in `docs/cli.md` from one shared
//! pure-Rust core (zero GPUI / zero CEF binary linkage required):
//! 1. Composable Playwright-style locators, open Shadow DOM piercing,
//!    cross-origin OOPIF frame chains (`Target.setAutoAttach(flatten: true)`),
//!    compact revision-pinned ARIA snapshot refs (`@e14`), strict-mode
//!    disambiguation, 5-step actionability, and race-free compound waiters.
//! 2. Sandboxed Lua 5.4 workflow runtime (`omasium run`) with bounded memory &
//!    instruction limits, `omasium-broker` authority enforcement,
//!    `omasium-extract` Markdown extraction, network `page:route`, and
//!    instant takeover/revocation interruption via VM hooks.
//! 3. Optional gated dev-profile CDP bridge guard (`DevCdpGuard`) strictly
//!    excluding `Main` / persistent human profiles and `Private` windows.

#![forbid(unsafe_code)]

pub mod actionability;
pub mod authority;
pub mod dev_cdp;
pub mod error;
pub mod locator;
pub mod lua_runtime;
pub mod network;
pub mod trace;
pub mod waiter;

pub use actionability::{
    ActionKind, ActionOptions, ActionTarget, ActionabilityEngine, ActionabilityOutcome,
    BoundingBox, CdpActionabilityPlanner, ClickHook, ComputedVisibility, ElementProbe,
    EventSubscriptionId, FakeElement, FakeFrame, FakeOverlay, FakePage, FakePageBackend,
    NavigationResult, PageBackend, RecordedPageAction, ScreenshotArtifact, ScreenshotOptions,
    TabMeta, UpstreamResponder, WaitState,
};
pub use authority::{BrokerDispatcher, DevEvalGrant, SessionAuthority, action_response_to_result};
pub use dev_cdp::{
    CdpBindTransport, DevCdpBearerToken, DevCdpGuard, DevCdpSessionHandle, DevCdpSessionSpec,
    DevCdpSessionState, DevProfileKind, REQUIRED_UNIX_SOCKET_MODE, constant_time_eq,
};
pub use error::{
    ActionabilityCheck, AutomationError, CancelReason, CancelToken, CandidateSummary, DevCdpError,
};
pub use locator::{
    AriaSnapshot, CdpCommand, ControlState, FrameHopPlan, FrameLocator, Locator, LocatorFilter,
    LocatorSegment, NthSelector, ResolutionPlan, RoleOptions, SelectorAtom, SnapshotNode,
    TextMatcher, compile_resolution_plan, normalize_snapshot_ref, normalize_ws,
    parse_frame_selector, resolve_strict, text_matches,
};
pub use lua_runtime::{
    LuaWorkflowConfig, LuaWorkflowLimits, LuaWorkflowResult, WorkflowEntry, discover_workflows,
    run_lua_workflow,
};
pub use network::{
    AbortReason, ConsoleEvent, DialogEvent, DownloadEvent, NetworkRequest, NetworkResponse,
    PageErrorEvent, PageEvent, PendingRouteRequest, PopupEvent, REDACTED_PLACEHOLDER, RequestEvent,
    ResponseEvent, RouteAction, RouteEntry, RouteHandler, RouteId, RouteRegistry,
    RustRouteCallback, UrlPattern, is_sensitive_header, redact_headers, redact_url,
    redact_url_origin, redact_url_origin_path, redact_url_pattern, resolve_route_action,
};
pub use trace::{
    TRACE_BUNDLE_VERSION, TraceActionEntry, TraceBundle, TraceConsoleEntry, TraceNetworkEntry,
    TraceRecord, TraceRecorder, TraceScreenshotEntry,
};
pub use waiter::{
    ArmedWait, WaitOptions, expect_console, expect_dialog, expect_download, expect_event,
    expect_navigation, expect_popup, expect_response, wait_for_url,
};

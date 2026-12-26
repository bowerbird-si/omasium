//! Multi-tab IPC wire protocol shared between the GPUI shell host (`engine.rs`)
//! and the single shared `omasium-cef --live` helper process (`bin/omasium-cef/live.rs`).
//!
//! Kept free of GPUI, `omasium-core`, and `cef` imports so both binaries compile
//! against the exact same typed frames while leaving the legacy Phase 1/2
//! single-tab `--live` handshake 100% intact for `tests/gpu_accelerated_live.rs`
//! and keeping [`HelperMessage`] strictly backward compatible with existing
//! exhaustive callers in `web.rs`.

use std::net::{Ipv4Addr, Ipv6Addr};

use omasium::{Control, Event, PageLayout, Route};
use serde::{Deserialize, Serialize};

/// CEF allocates child views independently from the shell's ordinary and
/// DevTools IDs. Keep all three ranges exactly representable in JSON clients.
pub const CHILD_VIEW_BASE: u64 = 1 << 48;
pub const POPUP_VIEW_BASE: u64 = 1 << 49;

/// Maximum accepted raw Reader Mode figure image payload (8 MiB).
#[allow(dead_code)]
pub const MAX_READER_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Environment flag set by the GPUI multi-tab shell when spawning `omasium-cef --live`.
/// When unset, `omasium-cef --live` runs the legacy single-tab handshake.
pub const MULTI_TAB_ENV: &str = "OMASIUM_MULTI_TAB";

/// Environment flag opting in to typed [`HelperExtensionEvent`] frames (Shield,
/// Downloads, Media/Audio) alongside core [`HelperMessage`] frames via [`HelperPacket`].
#[allow(dead_code)]
pub const EXTENDED_EVENTS_ENV: &str = "OMASIUM_EXTENDED_EVENTS";

/// Optional path to `custom-filters.txt` used by the shared `omasium-shield` engine
/// inside `omasium-cef` (defaults to `$XDG_CONFIG_HOME/omasium/shield/custom-filters.txt`).
#[allow(dead_code)]
pub const SHIELD_CUSTOM_FILTERS_ENV: &str = "OMASIUM_SHIELD_CUSTOM_FILTERS";

/// Optional path to a pre-compiled `engine.dat` binary snapshot for `< 20 ms` cold load.
#[allow(dead_code)]
pub const SHIELD_SNAPSHOT_PATH_ENV: &str = "OMASIUM_SHIELD_SNAPSHOT_PATH";

/// Optional path to an extra ABP/uBO filter list file loaded into the shared `Shield`.
#[allow(dead_code)]
pub const SHIELD_EXTRA_RULES_ENV: &str = "OMASIUM_SHIELD_EXTRA_RULES";

/// Optional download destination directory (defaults to `$HOME/Downloads`).
#[allow(dead_code)]
pub const DOWNLOADS_DIR_ENV: &str = "OMASIUM_DOWNLOADS_DIR";

/// Set to `"0"` or `"false"` to disable `user.xdg.origin.url` xattr writes on ordinary
/// completed downloads (Private views ALWAYS suppress the xattr regardless of this flag).
#[allow(dead_code)]
pub const DOWNLOADS_ORIGIN_XATTR_ENV: &str = "OMASIUM_DOWNLOADS_ORIGIN_XATTR";

/// Set to `"1"` when launching `omasium-cef` under a dark Omarchy theme so Chromium
/// starts with dark native UI & WebUI defaults prior to per-view CDP sync.
#[allow(dead_code)]
pub const INITIAL_DARK_MODE_ENV: &str = "OMASIUM_INITIAL_DARK_MODE";

/// Optional initial `0xRRGGBB` hex background color passed on helper launch to avoid
/// pre-paint flashes before the first `HostCommand::SetColorScheme` arrives.
#[allow(dead_code)]
pub const INITIAL_BG_RGB_ENV: &str = "OMASIUM_INITIAL_BG_RGB";

/// Optional persistent CEF `root_cache_path` passed to `omasium-cef --live` in
/// multi-tab mode so logins, cookies, and per-profile isolated `RequestContext`
/// directories persist cleanly across browser restarts.
#[allow(dead_code)]
pub const CEF_ROOT_CACHE_ENV: &str = "OMASIUM_CEF_ROOT_CACHE";

/// Context-menu parameters extracted from CEF's `CefContextMenuParams` on right-click
/// in view-relative logical coordinates.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextMenuRequest {
    pub view_id: u64,
    pub x: i32,
    pub y: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_url: Option<String>,
    pub page_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_text: Option<String>,
    pub is_editable: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub can_cut: bool,
    pub can_copy: bool,
    pub can_paste: bool,
    pub can_select_all: bool,
    pub is_image: bool,
}

/// Frame-level editing or page actions triggered from Omasium's native GPUI context menu.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextMenuEditAction {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
    SaveImage { url: String },
    ViewSource,
}

/// Per-host or global Shield posture mirrored across IPC, SQLite, and `omasium-shield`.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShieldMode {
    /// All Shield filtering, hygiene, scriptlets, and cosmetics are bypassed on this host.
    Off,
    /// Balanced default protection (`docs/shield.md` §3).
    #[default]
    Standard,
    /// Heightened protection (`docs/shield.md` §3).
    Strict,
}

#[allow(dead_code)]
impl ShieldMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Standard => "standard",
            Self::Strict => "strict",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "standard" => Some(Self::Standard),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Wire representation of a single blocked/surrogate/pruned entry for the `About` tab log.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShieldBlockedEntry {
    pub host: String,
    pub url: String,
    pub resource_type: String,
    pub matched_rule: Option<String>,
    pub layer: String,
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cname_target: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PageAdapter {
    Generic,
    Wikipedia,
    HackerNews,
    NewsArticle,
    NewsFront,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageStyle {
    pub family: omasium_config::ReaderFontFamily,
    pub sans: String,
    pub serif: String,
    pub mono: String,
    pub adapter: PageAdapter,
    pub dark: bool,
    pub background: u32,
    pub surface: u32,
    pub foreground: u32,
    pub muted: u32,
    pub accent: u32,
    pub visited: u32,
    pub border: u32,
    pub selection: u32,
    pub selection_text: u32,
    pub danger: u32,
}

/// Commands sent from the GPUI shell host to the shared `omasium-cef` helper.
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HostCommand {
    /// Create a new windowless CEF browser view inside the shared helper.
    CreateView {
        view_id: u64,
        route: Route,
        layout: PageLayout,
        target_fps: u32,
        initially_hidden: bool,
        a11y_enabled: bool,
        /// When `true`, launches inside an isolated in-memory incognito
        /// `CefRequestContext` (`cache_path = ""`, `persist_session_cookies = 0`)
        /// shared only with the ephemeral Private workspace and purged when closed.
        #[serde(default)]
        is_private: bool,
        /// Optional non-default persistent profile storage key (e.g. `"studio"`).
        /// When `Some(key)` and `is_private == false`, CEF opens the view in a
        /// dedicated persistent `CefRequestContext` under `<root_cache>/profile-<key>`
        /// so cookies, localStorage, IndexedDB, and sign-ins stay isolated from `Main`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_storage_key: Option<String>,
    },
    /// Close an existing view cleanly (or forcefully during teardown).
    CloseView { view_id: u64, forced: bool },
    /// Toggle view visibility (`CefBrowserHost::WasHidden`).
    ///
    /// Per Phase 3 E4 findings, setting `hidden = true` immediately retires the
    /// view's owned Vulkan GPU slot pool and emits `PoolDestroy` to GPUI; setting
    /// `hidden = false` re-enables pool allocation and invalidates the view.
    SetHidden { view_id: u64, hidden: bool },
    /// Route a per-view navigation, input, resize, zoom, or accessibility command.
    ViewControl { view_id: u64, control: Control },
    /// Close all open views and exit the CEF message loop cleanly.
    Shutdown,

    // --- Additive Phase 5.2B Shield, Downloads & Media Controls ---
    /// Opt in/out of receiving [`HelperExtensionEvent`] frames on the control socket.
    EnableExtendedEvents { enabled: bool },
    /// Mark a view as Private so downloads suppress `user.xdg.origin.url` xattrs
    /// and carry `is_private = true` (never persisted to SQLite `Archive -> Downloads`).
    SetViewPrivacy { view_id: u64, is_private: bool },
    /// Keep a playing video on its original document while the live tab floats.
    SetFloatingVideo { view_id: u64, active: bool },
    /// Local top-level styles, independent of Shield posture.
    SetSiteStyles { rules: omasium::site_styles::Styles },
    /// Update the shared `omasium-shield` global default posture (`Off | Standard | Strict`)
    /// from Settings Control Centre or `config.lua` without discarding per-host overrides.
    SetDefaultShieldMode { mode: ShieldMode },
    /// Update the shared `omasium-shield` per-host posture (`Off | Standard | Strict`)
    /// and reload open views currently committed to `host` (`docs/shield.md` §3).
    SetHostShieldMode { host: String, mode: ShieldMode },
    /// Allow `host` to load when embedded on first-party `on_site` (`docs/shield.md` §3).
    AllowShieldHost { host: String, on_site: String },
    /// 1-click Element Zapper: append `host##selector` to `custom-filters.txt`,
    /// hot-swap the shared `ArcSwap<Engine>`, and hide matching elements immediately.
    ZapSelector {
        view_id: u64,
        host: String,
        selector: String,
    },
    /// Undo the most recent Element Zapper rule and hot-swap the shared engine.
    UndoZapSelector { view_id: u64 },
    /// Query the live per-view Shield status and recent blocked-request log.
    QueryShieldLog { view_id: u64 },
    /// Reconfigure the download destination directory and provenance xattr toggle.
    ConfigureDownloads {
        download_dir: String,
        write_origin_xattr: bool,
        #[serde(default)]
        ask_where: bool,
    },
    ResolveDownloadPath {
        view_id: u64,
        download_id: u32,
        path: Option<String>,
    },
    /// Programmatically initiate a download through `CefBrowserHost::StartDownload`.
    StartDownload { view_id: u64, url: String },
    /// Pause an in-progress CEF download via `CefDownloadItemCallback::Pause`.
    PauseDownload { download_id: u32 },
    /// Resume a paused CEF download via `CefDownloadItemCallback::Resume`.
    ResumeDownload { download_id: u32 },
    /// Cancel an active/paused CEF download and remove partial `.crdownload` files cleanly.
    CancelDownload { download_id: u32 },
    /// Mute or unmute a live CEF view via `CefBrowserHost::SetAudioMuted`.
    SetTabMuted { view_id: u64, muted: bool },

    // --- Additive Phase 5 WebAuthn / Passkey Modal IPC (`BWB-1691`) ---
    /// Resolve an in-flight WebAuthn ceremony Promise in `view_id` with a serialized
    /// [`omasium_webauthn::WebAuthnResponse`] JSON payload.
    WebAuthnResolve {
        request_id: String,
        view_id: u64,
        response_json: String,
    },
    /// Reject an in-flight WebAuthn ceremony Promise in `view_id` with a spec-compliant
    /// W3C `DOMException(message, dom_error_name)`.
    WebAuthnReject {
        request_id: String,
        view_id: u64,
        dom_error_name: String,
        message: String,
    },
    /// Explicit human-triggered `"Use Chromium dialog…"` escape hatch: replay the
    /// untouched original `navigator.credentials.create/get` call into Chromium's dialog.
    WebAuthnFallbackToChromium { request_id: String, view_id: u64 },

    // --- Additive Live-UX Context Menu & System Color-Scheme Passthrough ---
    /// Execute a context-menu editing/media/source action on `view_id`'s focused frame.
    ContextMenuAction {
        view_id: u64,
        action: ContextMenuEditAction,
    },
    /// Synchronize the live Omarchy system color scheme (`prefers-color-scheme`) and
    /// default background color across all current and future CEF views without reload.
    SetColorScheme { dark: bool, background_rgb: u32 },
    /// Replace the owned main-document stylesheet, or remove it with `None`.
    SetPageStyle {
        view_id: u64,
        document: u64,
        style: Option<PageStyle>,
    },

    // --- Additive Live Reader Mode DOM Snapshot & Figure Image Bridge (`BWB-1578`) ---
    /// Capture a live, post-JS DOM + `getComputedStyle` snapshot from `view_id`'s main
    /// frame via in-process CDP `Runtime.evaluate` (`omasium_extract::live_dom_snapshot_js`).
    ExtractDomSnapshot { view_id: u64, request_id: u64 },
    /// Fetch a bounded, cookieless, Shield-checked Reader Mode figure image through
    /// `view_id`'s CEF context (reusing Chromium's HTTP cache & TLS stack).
    FetchReaderImage {
        view_id: u64,
        request_id: u64,
        url: String,
    },

    // --- Additive Wave 1: Docked DevTools, Inspect Element, Find, Print/PDF & Permissions ---
    /// Open (or refocus) an offscreen Chromium DevTools view attached to `target_view_id`,
    /// rendered directly into Omasium's GPUI viewport under `devtools_view_id`.
    /// When `inspect_at` is `Some((x, y))`, highlights and selects the DOM node at `(x, y)`.
    OpenDevTools {
        target_view_id: u64,
        devtools_view_id: u64,
        layout: PageLayout,
        target_fps: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inspect_at: Option<(i32, i32)>,
    },
    /// Close the DevTools instance attached to `target_view_id`.
    CloseDevTools { target_view_id: u64 },
    /// Focus DevTools on the DOM element at logical coordinates `(x, y)` in `target_view_id`.
    InspectElementAt { target_view_id: u64, x: i32, y: i32 },
    /// Activate or cancel Chromium's live element-picker overlay (`Overlay.setInspectMode`)
    /// on `target_view_id`.
    SetInspectPicker { target_view_id: u64, active: bool },
    /// Run or step an in-page text search via `CefBrowserHost::Find`.
    FindInPage {
        view_id: u64,
        search_text: String,
        forward: bool,
        match_case: bool,
        find_next: bool,
    },
    /// Stop in-page text search via `CefBrowserHost::StopFinding`.
    StopFinding { view_id: u64, clear_selection: bool },
    /// Export `view_id` as a tagged PDF with outline via `CefBrowserHost::PrintToPdf`.
    PrintToPdf {
        view_id: u64,
        request_id: u64,
        path: String,
        #[serde(default)]
        landscape: bool,
        #[serde(default = "default_true")]
        print_background: bool,
    },
    /// Answer an in-flight CEF `PermissionHandler` media or browser permission prompt.
    RespondPermission {
        prompt_id: u64,
        allow: bool,
        #[serde(default)]
        granted_media_mask: u32,
    },

    // --- Additive Wave 2: Live RAM Freeze/Thaw & Vault Autofill ---
    /// Freeze or thaw a background tab via CDP `Page.setWebLifecycleState("frozen"|"active")`
    /// (Phase 3 `E1`: `0` CPU ticks, `12 ms` wake, `100%` draft intact).
    SetWebLifecycleState { view_id: u64, frozen: bool },
    /// Resolve a pending JavaScript `beforeunload` confirmation dialog on `view_id`.
    RespondBeforeUnload { view_id: u64, allow: bool },
    /// Fill owner-approved vault credentials into the active page's login form
    /// (strictly browser-process origin-verified; credentials never logged or stored).
    FillVaultCredentials {
        view_id: u64,
        username: String,
        password: String,
        #[serde(default)]
        submit: bool,
    },

    // --- Additive Wave 3: Internal In-Process CEF CDP Bridge (Zero Debug Port) ---
    /// Execute a single in-process Chromium DevTools Protocol method against `view_id`
    /// via `CefBrowserHost::SendDevToolsMessage` + `DevToolsMessageObserver`.
    /// Never opens an external TCP/WebSocket debug port.
    ExecuteCdp {
        view_id: u64,
        request_id: u64,
        method: String,
        #[serde(default)]
        params: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
}

fn default_true() -> bool {
    true
}

/// Core view lifecycle and paint events emitted by `omasium-cef` back to the GPUI shell host.
///
/// When `HelperMessage::ViewEvent` carries `Update::Paint` or `Update::PopupPaint`,
/// the exact BGRA pixel payload (`pixel_bytes(width, height)`) immediately follows
/// the length-prefixed JSON frame on the same socket write.
#[derive(Debug, Serialize, Deserialize)]
#[allow(clippy::enum_variant_names)]
pub enum HelperMessage {
    ViewCreated { view_id: u64 },
    ViewClosed { view_id: u64 },
    ViewCreateFailed { view_id: u64, reason: String },
    ViewEvent { view_id: u64, event: Event },
}

/// Typed live Shield, Downloads, and Audio/Media events emitted by `omasium-cef`
/// whenever extended events are enabled (`EXTENDED_EVENTS_ENV` or `EnableExtendedEvents`).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperExtensionEvent {
    /// Emitted whenever Shield cancels a request, serves a `$redirect` surrogate,
    /// injects `$csp`, prunes YouTube player JSON, or applies Layer 1 URL hygiene.
    ShieldBlocked {
        view_id: u64,
        entry: ShieldBlockedEntry,
        blocked_count: u64,
    },
    /// Emitted when a view's aggregate Shield posture or blocked counter changes.
    ShieldStatsUpdated {
        view_id: u64,
        host: String,
        mode: ShieldMode,
        blocked_count: u64,
        show_lowered_indicator: bool,
    },
    /// Reply to [`HostCommand::QueryShieldLog`] with the full per-view status & log.
    ShieldLogSnapshot {
        view_id: u64,
        host: String,
        mode: ShieldMode,
        blocked_count: u64,
        show_lowered_indicator: bool,
        entries: Vec<ShieldBlockedEntry>,
    },
    /// Emitted after [`HostCommand::ZapSelector`] persists and hot-swaps a custom rule.
    ShieldCustomRuleApplied {
        view_id: u64,
        host: String,
        selector: String,
        filter_rule: String,
    },
    ChooseDownloadPath {
        view_id: u64,
        download_id: u32,
        suggested_name: String,
    },
    MediaError {
        view_id: u64,
        document: u64,
        code: u8,
        h264: bool,
        aac: bool,
    },
    /// Emitted from `CefDownloadHandler::OnBeforeDownload`.
    DownloadStarted {
        download_id: u32,
        view_id: u64,
        url: String,
        original_url: String,
        suggested_name: String,
        full_path: String,
        mime_type: String,
        total_bytes: i64,
        is_private: bool,
    },
    /// Emitted from `CefDownloadHandler::OnDownloadUpdated` while in progress / paused.
    DownloadProgress {
        download_id: u32,
        view_id: u64,
        full_path: String,
        received_bytes: i64,
        total_bytes: i64,
        percent_complete: i32,
        current_speed: i64,
        is_paused: bool,
        is_private: bool,
    },
    /// Emitted from `CefDownloadHandler::OnDownloadUpdated` upon completion.
    DownloadCompleted {
        download_id: u32,
        view_id: u64,
        url: String,
        full_path: String,
        mime_type: String,
        received_bytes: i64,
        total_bytes: i64,
        is_private: bool,
        origin_xattr_written: bool,
    },
    /// Emitted from `CefDownloadHandler::OnDownloadUpdated` when cancelled or interrupted.
    DownloadCancelled {
        download_id: u32,
        view_id: u64,
        full_path: String,
        interrupted: bool,
        partial_removed: bool,
        is_private: bool,
    },
    /// Emitted on `SetTabMuted`, audible HTML5/WebAudio playback transitions, or
    /// `DisplayHandler::OnMediaAccessChange`.
    AudioStateChanged {
        view_id: u64,
        audible: bool,
        muted: bool,
        has_video_access: bool,
        has_audio_access: bool,
    },
    /// Emitted when a view's site favicon is fetched and decoded (bounded ≤ 64 KiB).
    FaviconUpdated {
        view_id: u64,
        page_url: String,
        mime_type: String,
        bytes: Vec<u8>,
    },
    /// Emitted when a page invokes `navigator.credentials.create/get({ publicKey })`
    /// intercepted by the document-start WebAuthn bridge (`BWB-1691`).
    ///
    /// `frame_url`, `cross_origin`, and `permissions_policy_allowed` are strictly
    /// populated by the trusted `omasium-cef` browser process — NEVER from page JS.
    WebAuthnRequest {
        request_id: String,
        view_id: u64,
        frame_url: String,
        cross_origin: bool,
        permissions_policy_allowed: bool,
        request_json: String,
    },
    /// Emitted when the page aborts an in-flight WebAuthn ceremony via `AbortSignal`,
    /// navigates away, or closes the view.
    WebAuthnAborted { request_id: String, view_id: u64 },
    /// Emitted when the user right-clicks inside a CEF web view, suppressing Chromium's
    /// unstyled popup so GPUI renders an Omarchy-themed context menu instead.
    ContextMenuRequested(ContextMenuRequest),
    /// Reply to [`HostCommand::ExtractDomSnapshot`] with the live rendered DOM snapshot
    /// (bounded `<= 4 MiB` HTML) or an explicit error so GPUI can fall back cleanly.
    DomSnapshotReady {
        view_id: u64,
        request_id: u64,
        url: String,
        title: String,
        html: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selection_html: Option<String>,
        #[serde(default)]
        truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Reply to [`HostCommand::FetchReaderImage`] with base64-encoded image bytes and
    /// intrinsic pixel dimensions, or an error for graceful alt-text fallback.
    ReaderImageReady {
        view_id: u64,
        request_id: u64,
        url: String,
        mime_type: String,
        data_b64: String,
        width: u32,
        height: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Emitted when an attached offscreen DevTools view opens or closes.
    DevToolsStateChanged {
        target_view_id: u64,
        devtools_view_id: u64,
        open: bool,
    },
    /// Emitted by `CefFindHandler::OnFindResult` during live `Ctrl+F` page search.
    FindResultUpdated {
        view_id: u64,
        identifier: i32,
        count: i32,
        active_match_ordinal: i32,
        final_update: bool,
    },
    /// Emitted by `CefPdfPrintCallback::OnPdfPrintFinished` after `Ctrl+P` PDF export.
    PdfPrintFinished {
        view_id: u64,
        request_id: u64,
        path: String,
        ok: bool,
    },
    /// Emitted by `CefPermissionHandler` when a site requests camera, mic, screen share,
    /// geolocation, notifications, clipboard, or other browser permissions.
    PermissionRequested {
        prompt_id: u64,
        view_id: u64,
        origin: String,
        permissions: Vec<String>,
        is_media: bool,
        raw_mask: u32,
    },
    /// Emitted when CEF dismisses an in-flight permission prompt (e.g. navigation or close).
    PermissionPromptDismissed { prompt_id: u64, view_id: u64 },
    /// Reply to [`HostCommand::ExecuteCdp`] carrying the JSON result payload or CDP error.
    CdpResponse {
        view_id: u64,
        request_id: u64,
        ok: bool,
        #[serde(default)]
        result: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Acknowledgement emitted after Chromium executes `Page.setWebLifecycleState` on `view_id`.
    WebLifecycleStateApplied {
        view_id: u64,
        frozen: bool,
        ok: bool,
    },
    /// Emitted when a tab triggers a `beforeunload` confirmation dialog during navigation/close.
    BeforeUnloadRequested { view_id: u64, is_reload: bool },
    /// Emitted when a `beforeunload` dialog cancels close/hibernation to protect an unsaved draft.
    BeforeUnloadCancelled { view_id: u64 },
    /// CEF owns the new browsing context. Adopt it without navigating either page.
    BrowserChildCreated {
        opener_view_id: u64,
        opener_document: u64,
        background: bool,
        view_id: u64,
        target: String,
    },
    /// Emitted when a web page requests navigation to a non-HTTP external
    /// protocol URI (e.g. `claude://`, `vscode://`, `slack://`, `mailto:`).
    ExternalProtocolRequested {
        view_id: u64,
        origin: String,
        scheme: String,
        url: String,
        user_gesture: bool,
    },
}

impl HelperPacket {
    /// Returns the owning `view_id` for routing helper packets across multiple
    /// GPUI windows sharing one app-level `omasium-cef` helper (`Astra P1 #11`).
    #[allow(dead_code)]
    #[must_use]
    pub fn route_view_id(&self) -> u64 {
        match self {
            Self::Core(
                HelperMessage::ViewCreated { view_id }
                | HelperMessage::ViewClosed { view_id }
                | HelperMessage::ViewCreateFailed { view_id, .. }
                | HelperMessage::ViewEvent { view_id, .. },
            ) => *view_id,
            Self::Extended(ext) => match ext {
                HelperExtensionEvent::ShieldBlocked { view_id, .. }
                | HelperExtensionEvent::ShieldStatsUpdated { view_id, .. }
                | HelperExtensionEvent::ShieldLogSnapshot { view_id, .. }
                | HelperExtensionEvent::ShieldCustomRuleApplied { view_id, .. }
                | HelperExtensionEvent::ChooseDownloadPath { view_id, .. }
                | HelperExtensionEvent::MediaError { view_id, .. }
                | HelperExtensionEvent::DownloadStarted { view_id, .. }
                | HelperExtensionEvent::DownloadProgress { view_id, .. }
                | HelperExtensionEvent::DownloadCompleted { view_id, .. }
                | HelperExtensionEvent::DownloadCancelled { view_id, .. }
                | HelperExtensionEvent::AudioStateChanged { view_id, .. }
                | HelperExtensionEvent::FaviconUpdated { view_id, .. }
                | HelperExtensionEvent::WebAuthnRequest { view_id, .. }
                | HelperExtensionEvent::WebAuthnAborted { view_id, .. }
                | HelperExtensionEvent::DomSnapshotReady { view_id, .. }
                | HelperExtensionEvent::ReaderImageReady { view_id, .. }
                | HelperExtensionEvent::FindResultUpdated { view_id, .. }
                | HelperExtensionEvent::PdfPrintFinished { view_id, .. }
                | HelperExtensionEvent::PermissionRequested { view_id, .. }
                | HelperExtensionEvent::PermissionPromptDismissed { view_id, .. }
                | HelperExtensionEvent::CdpResponse { view_id, .. }
                | HelperExtensionEvent::WebLifecycleStateApplied { view_id, .. }
                | HelperExtensionEvent::BeforeUnloadRequested { view_id, .. }
                | HelperExtensionEvent::BeforeUnloadCancelled { view_id }
                | HelperExtensionEvent::ExternalProtocolRequested { view_id, .. } => *view_id,
                HelperExtensionEvent::BrowserChildCreated { opener_view_id, .. } => *opener_view_id,
                HelperExtensionEvent::ContextMenuRequested(req) => req.view_id,
                HelperExtensionEvent::DevToolsStateChanged { target_view_id, .. } => {
                    *target_view_id
                }
            },
        }
    }
}

/// Validate a remote Reader Mode figure image URL against scheme and SSRF rules:
/// allows `https://` public hosts and `http(s)://localhost` / loopback only,
/// rejecting `file://`, dangerous schemes, and RFC1918/link-local/CGNAT private targets.
#[allow(dead_code)]
pub fn validate_reader_image_url(raw: &str) -> Result<(), &'static str> {
    let url = raw.trim();
    if url.is_empty() {
        return Err("empty image URL");
    }
    if url.len() > 8192 {
        return Err("image URL too long");
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("image URL contains invalid characters");
    }
    let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("unsupported image URL scheme");
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err("missing image URL host");
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return Err("missing image URL host");
    }

    let (host, is_ipv6_literal) = if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err("invalid IPv6 image host");
        };
        if ipv6.is_empty()
            || (!tail.is_empty()
                && !tail
                    .strip_prefix(':')
                    .is_some_and(|p| !p.is_empty() && p.parse::<u16>().is_ok()))
        {
            return Err("invalid IPv6 image host");
        }
        (ipv6, true)
    } else {
        let (h, port) = match host_port.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (host_port, None),
        };
        if let Some(p) = port
            && (p.is_empty() || p.parse::<u16>().is_err())
        {
            return Err("invalid image URL port");
        }
        if h.is_empty() || h.starts_with('.') || h.ends_with('.') || h.contains("..") {
            return Err("invalid image URL host");
        }
        (h, false)
    };

    let lower = host.to_ascii_lowercase();
    if is_ipv6_literal {
        let ip: Ipv6Addr = host.parse().map_err(|_| "invalid IPv6 address")?;
        if ip.is_loopback() {
            return Ok(());
        }
        if !is_https {
            return Err("http image URLs are restricted to localhost");
        }
        if is_blocked_ipv6(ip) {
            return Err("private-network IPv6 image target blocked");
        }
        return Ok(());
    }

    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        if ip.is_loopback() {
            return Ok(());
        }
        if !is_https {
            return Err("http image URLs are restricted to localhost");
        }
        if is_blocked_ipv4(ip) {
            return Err("private-network IPv4 image target blocked");
        }
        return Ok(());
    }

    if lower == "localhost" {
        return Ok(());
    }
    if !is_https {
        return Err("http image URLs are restricted to localhost");
    }
    if lower == "metadata.google.internal"
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return Err("internal image host blocked");
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return Err("invalid hostname characters");
    }
    Ok(())
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    let is_cgnat = a == 100 && (64..=127).contains(&b);
    ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || is_cgnat
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return !v4.is_loopback() && is_blocked_ipv4(v4);
    }
    let seg0 = ip.segments()[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    ip.is_unspecified() || ip.is_multicast() || is_unique_local || is_link_local
}

/// Encode raw bytes as standard RFC 4648 base64 (zero external crate dependencies).
#[allow(dead_code)]
#[must_use]
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match rem.len() {
        1 => {
            let n = u32::from(rem[0]) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Decode standard/URL-safe base64 ignoring ASCII whitespace, enforcing `max_bytes`.
#[allow(dead_code)]
#[must_use]
pub fn base64_decode(input: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(((input.len() / 4) * 3).min(max_bytes));
    let mut buf = [0u8; 4];
    let mut buf_len = 0usize;
    let mut pad_in_quad = 0usize;
    let mut finished = false;

    for &b in input.as_bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if finished {
            return None;
        }
        if b == b'=' {
            if buf_len < 2 {
                return None;
            }
            pad_in_quad += 1;
            buf[buf_len] = 0;
            buf_len += 1;
        } else {
            if pad_in_quad > 0 {
                return None;
            }
            let val = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                _ => return None,
            };
            buf[buf_len] = val;
            buf_len += 1;
        }
        if buf_len == 4 {
            let emit = match pad_in_quad {
                0 => 3,
                1 => 2,
                2 => 1,
                _ => return None,
            };
            if out.len().saturating_add(emit) > max_bytes {
                return None;
            }
            let n = (u32::from(buf[0]) << 18)
                | (u32::from(buf[1]) << 12)
                | (u32::from(buf[2]) << 6)
                | u32::from(buf[3]);
            out.push(((n >> 16) & 0xff) as u8);
            if emit >= 2 {
                out.push(((n >> 8) & 0xff) as u8);
            }
            if emit >= 3 {
                out.push((n & 0xff) as u8);
            }
            if pad_in_quad > 0 {
                finished = true;
            }
            buf_len = 0;
            pad_in_quad = 0;
        }
    }

    if pad_in_quad > 0 || buf_len == 1 {
        return None;
    }
    if buf_len == 2 {
        if out.len().saturating_add(1) > max_bytes {
            return None;
        }
        let n = (u32::from(buf[0]) << 18) | (u32::from(buf[1]) << 12);
        out.push(((n >> 16) & 0xff) as u8);
    } else if buf_len == 3 {
        if out.len().saturating_add(2) > max_bytes {
            return None;
        }
        let n = (u32::from(buf[0]) << 18) | (u32::from(buf[1]) << 12) | (u32::from(buf[2]) << 6);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
    }
    Some(out)
}

/// Unified wire packet deserializing both core [`HelperMessage`] frames and
/// [`HelperExtensionEvent`] frames with zero wire-format change to [`HelperMessage`].
#[allow(dead_code)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HelperPacket {
    Core(HelperMessage),
    Extended(HelperExtensionEvent),
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium::{receive, send};

    #[test]
    fn browser_child_first_packet_routes_to_opener() {
        for view_id in [CHILD_VIEW_BASE + 1, POPUP_VIEW_BASE + 1] {
            let mut buf = Vec::new();
            send(
                &mut buf,
                &HelperExtensionEvent::BrowserChildCreated {
                    opener_view_id: 7,
                    opener_document: 15,
                    background: false,
                    view_id,
                    target: "about:blank".into(),
                },
            )
            .unwrap();
            let packet: HelperPacket = receive(&mut buf.as_slice()).unwrap();
            assert_eq!(packet.route_view_id(), 7);
        }
    }

    #[test]
    fn helper_packet_roundtrips_core_and_extended_wire_frames() {
        let mut buf = Vec::new();
        send(&mut buf, &HelperMessage::ViewCreated { view_id: 9 }).unwrap();
        send(
            &mut buf,
            &HelperExtensionEvent::ShieldBlocked {
                view_id: 9,
                entry: ShieldBlockedEntry {
                    host: "tracker.example".into(),
                    url: "https://tracker.example/a.js".into(),
                    resource_type: "script".into(),
                    matched_rule: Some("||tracker.example^".into()),
                    layer: "network_block".into(),
                    timestamp_ms: 1_700_000_000_000,
                    cname_target: None,
                },
                blocked_count: 1,
            },
        )
        .unwrap();
        send(
            &mut buf,
            &HelperExtensionEvent::DownloadCompleted {
                download_id: 4,
                view_id: 9,
                url: "https://example.com/file.bin".into(),
                full_path: "/tmp/file.bin".into(),
                mime_type: "application/octet-stream".into(),
                received_bytes: 2048,
                total_bytes: 2048,
                is_private: false,
                origin_xattr_written: true,
            },
        )
        .unwrap();
        send(
            &mut buf,
            &HelperExtensionEvent::FaviconUpdated {
                view_id: 9,
                page_url: "https://example.com/".into(),
                mime_type: "image/png".into(),
                bytes: vec![0x89, b'P', b'N', b'G'],
            },
        )
        .unwrap();
        send(
            &mut buf,
            &HelperExtensionEvent::AudioStateChanged {
                view_id: 9,
                audible: true,
                muted: true,
                has_video_access: false,
                has_audio_access: false,
            },
        )
        .unwrap();
        send(
            &mut buf,
            &HelperExtensionEvent::WebAuthnRequest {
                request_id: "omw-req-1".into(),
                view_id: 9,
                frame_url: "https://nomad.watch/login".into(),
                cross_origin: false,
                permissions_policy_allowed: true,
                request_json: r#"{"kind":"get","publicKey":{"challenge":"AAAA","rpId":"nomad.watch"}}"#
                    .into(),
            },
        )
        .unwrap();
        send(
            &mut buf,
            &HelperExtensionEvent::WebAuthnAborted {
                request_id: "omw-req-1".into(),
                view_id: 9,
            },
        )
        .unwrap();
        send(
            &mut buf,
            &HelperExtensionEvent::ContextMenuRequested(ContextMenuRequest {
                view_id: 9,
                x: 240,
                y: 180,
                link_url: Some("https://example.com/article".into()),
                src_url: Some("https://example.com/hero.png".into()),
                page_url: "https://example.com/".into(),
                selection_text: Some("selected text".into()),
                is_editable: true,
                can_undo: true,
                can_redo: false,
                can_cut: true,
                can_copy: true,
                can_paste: true,
                can_select_all: true,
                is_image: true,
            }),
        )
        .unwrap();

        send(
            &mut buf,
            &HelperExtensionEvent::ExternalProtocolRequested {
                view_id: 9,
                origin: "https://claude.ai".into(),
                scheme: "claude".into(),
                url: "claude://claude.ai/login/callback?code=abc".into(),
                user_gesture: true,
            },
        )
        .unwrap();

        let mut slice = buf.as_slice();
        assert!(matches!(
            receive::<HelperPacket>(&mut slice).unwrap(),
            HelperPacket::Core(HelperMessage::ViewCreated { view_id: 9 })
        ));
        assert!(matches!(
            receive::<HelperPacket>(&mut slice).unwrap(),
            HelperPacket::Extended(HelperExtensionEvent::ShieldBlocked {
                view_id: 9,
                blocked_count: 1,
                ..
            })
        ));
        assert!(matches!(
            receive::<HelperPacket>(&mut slice).unwrap(),
            HelperPacket::Extended(HelperExtensionEvent::DownloadCompleted {
                download_id: 4,
                origin_xattr_written: true,
                ..
            })
        ));
        assert!(matches!(
            receive::<HelperPacket>(&mut slice).unwrap(),
            HelperPacket::Extended(HelperExtensionEvent::FaviconUpdated { view_id: 9, .. })
        ));
        assert!(matches!(
            receive::<HelperPacket>(&mut slice).unwrap(),
            HelperPacket::Extended(HelperExtensionEvent::AudioStateChanged {
                view_id: 9,
                audible: true,
                muted: true,
                ..
            })
        ));
        assert!(matches!(
            receive::<HelperPacket>(&mut slice).unwrap(),
            HelperPacket::Extended(HelperExtensionEvent::WebAuthnRequest {
                ref request_id,
                view_id: 9,
                ref frame_url,
                cross_origin: false,
                permissions_policy_allowed: true,
                ..
            }) if request_id == "omw-req-1" && frame_url == "https://nomad.watch/login"
        ));
        assert!(matches!(
            receive::<HelperPacket>(&mut slice).unwrap(),
            HelperPacket::Extended(HelperExtensionEvent::WebAuthnAborted {
                ref request_id,
                view_id: 9,
            }) if request_id == "omw-req-1"
        ));
        assert!(matches!(
            receive::<HelperPacket>(&mut slice).unwrap(),
            HelperPacket::Extended(HelperExtensionEvent::ContextMenuRequested(ref req))
                if req.view_id == 9
                    && req.x == 240
                    && req.y == 180
                    && req.link_url.as_deref() == Some("https://example.com/article")
                    && req.src_url.as_deref() == Some("https://example.com/hero.png")
                    && req.selection_text.as_deref() == Some("selected text")
                    && req.is_editable
                    && req.is_image
        ));
        let ext_proto = receive::<HelperPacket>(&mut slice).unwrap();
        assert_eq!(ext_proto.route_view_id(), 9);
        assert!(matches!(
            ext_proto,
            HelperPacket::Extended(HelperExtensionEvent::ExternalProtocolRequested {
                view_id: 9,
                ref origin,
                ref scheme,
                ref url,
                user_gesture: true,
            }) if origin == "https://claude.ai"
                && scheme == "claude"
                && url == "claude://claude.ai/login/callback?code=abc"
        ));
    }

    #[test]
    fn host_commands_serialize_cleanly() {
        let cmds = vec![
            HostCommand::EnableExtendedEvents { enabled: true },
            HostCommand::SetViewPrivacy {
                view_id: 1,
                is_private: true,
            },
            HostCommand::SetDefaultShieldMode {
                mode: ShieldMode::Strict,
            },
            HostCommand::SetHostShieldMode {
                host: "example.com".into(),
                mode: ShieldMode::Off,
            },
            HostCommand::AllowShieldHost {
                host: "cdn.example.com".into(),
                on_site: "app.example.com".into(),
            },
            HostCommand::ZapSelector {
                view_id: 1,
                host: "example.com".into(),
                selector: ".banner".into(),
            },
            HostCommand::QueryShieldLog { view_id: 1 },
            HostCommand::PauseDownload { download_id: 3 },
            HostCommand::ResumeDownload { download_id: 3 },
            HostCommand::CancelDownload { download_id: 3 },
            HostCommand::SetTabMuted {
                view_id: 1,
                muted: true,
            },
            HostCommand::WebAuthnResolve {
                request_id: "omw-1".into(),
                view_id: 1,
                response_json: r#"{"kind":"assertion","credential":{"id":"abc"}}"#.into(),
            },
            HostCommand::WebAuthnReject {
                request_id: "omw-2".into(),
                view_id: 1,
                dom_error_name: "NotAllowedError".into(),
                message: "WebAuthn ceremony cancelled by user".into(),
            },
            HostCommand::WebAuthnFallbackToChromium {
                request_id: "omw-3".into(),
                view_id: 1,
            },
            HostCommand::ContextMenuAction {
                view_id: 1,
                action: ContextMenuEditAction::SaveImage {
                    url: "https://example.com/pic.png".into(),
                },
            },
            HostCommand::ContextMenuAction {
                view_id: 1,
                action: ContextMenuEditAction::ViewSource,
            },
            HostCommand::SetColorScheme {
                dark: true,
                background_rgb: 0x282828,
            },
            HostCommand::SetPageStyle { view_id: 1, document: 2, style: None },
            HostCommand::ExtractDomSnapshot {
                view_id: 7,
                request_id: 19,
            },
            HostCommand::FetchReaderImage {
                view_id: 7,
                request_id: 20,
                url: "https://upload.wikimedia.org/wikipedia/commons/d/d5/Rust_programming_language_black_logo.svg".into(),
            },
        ];
        let mut buf = Vec::new();
        for cmd in &cmds {
            send(&mut buf, cmd).unwrap();
        }
        send(
            &mut buf,
            &HelperExtensionEvent::ExternalProtocolRequested {
                view_id: 9,
                origin: "https://claude.ai".into(),
                scheme: "claude".into(),
                url: "claude://claude.ai/login/callback?code=abc".into(),
                user_gesture: true,
            },
        )
        .unwrap();

        let mut slice = buf.as_slice();
        for _ in &cmds {
            let _: HostCommand = receive(&mut slice).unwrap();
        }
    }

    #[test]
    fn dom_snapshot_and_reader_image_events_roundtrip_via_helper_packet() {
        let mut buf = Vec::new();
        send(
            &mut buf,
            &HelperExtensionEvent::DomSnapshotReady {
                view_id: 11,
                request_id: 77,
                url: "https://en.wikipedia.org/wiki/Rust".into(),
                title: "Rust - Wikipedia".into(),
                html: "<!doctype html><html><body><article><h1>Rust</h1></article></body></html>"
                    .into(),
                selection_html: Some("<p>Ownership model</p>".into()),
                truncated: false,
                error: None,
            },
        )
        .unwrap();
        send(
            &mut buf,
            &HelperExtensionEvent::DomSnapshotReady {
                view_id: 11,
                request_id: 78,
                url: "https://example.com/".into(),
                title: String::new(),
                html: String::new(),
                selection_html: None,
                truncated: false,
                error: Some("DOM snapshot evaluation timed out".into()),
            },
        )
        .unwrap();
        let raw_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        send(
            &mut buf,
            &HelperExtensionEvent::ReaderImageReady {
                view_id: 11,
                request_id: 99,
                url: "https://upload.wikimedia.org/wiki/diagram.png".into(),
                mime_type: "image/png".into(),
                data_b64: base64_encode(raw_png),
                width: 640,
                height: 360,
                error: None,
            },
        )
        .unwrap();

        send(
            &mut buf,
            &HelperExtensionEvent::ExternalProtocolRequested {
                view_id: 9,
                origin: "https://claude.ai".into(),
                scheme: "claude".into(),
                url: "claude://claude.ai/login/callback?code=abc".into(),
                user_gesture: true,
            },
        )
        .unwrap();

        let mut slice = buf.as_slice();
        assert!(matches!(
            receive::<HelperPacket>(&mut slice).unwrap(),
            HelperPacket::Extended(HelperExtensionEvent::DomSnapshotReady {
                view_id: 11,
                request_id: 77,
                ref url,
                ref title,
                ref html,
                selection_html: Some(ref sel),
                truncated: false,
                error: None,
            }) if url == "https://en.wikipedia.org/wiki/Rust"
                && title == "Rust - Wikipedia"
                && html.contains("<h1>Rust</h1>")
                && sel == "<p>Ownership model</p>"
        ));
        assert!(matches!(
            receive::<HelperPacket>(&mut slice).unwrap(),
            HelperPacket::Extended(HelperExtensionEvent::DomSnapshotReady {
                view_id: 11,
                request_id: 78,
                error: Some(ref err),
                ..
            }) if err.contains("timed out")
        ));
        match receive::<HelperPacket>(&mut slice).unwrap() {
            HelperPacket::Extended(HelperExtensionEvent::ReaderImageReady {
                view_id,
                request_id,
                mime_type,
                data_b64,
                width,
                height,
                error,
                ..
            }) => {
                assert_eq!(view_id, 11);
                assert_eq!(request_id, 99);
                assert_eq!(mime_type, "image/png");
                assert_eq!(width, 640);
                assert_eq!(height, 360);
                assert!(error.is_none());
                assert_eq!(
                    base64_decode(&data_b64, 1024).as_deref(),
                    Some(raw_png.as_slice())
                );
            }
            other => panic!("unexpected packet: {other:?}"),
        }
    }

    #[test]
    fn reader_image_url_validator_and_base64_enforce_security_bounds() {
        for allowed in [
            "https://upload.wikimedia.org/wikipedia/commons/thumb/a/a0/Test.png",
            "https://example.com:8443/img.webp?w=800",
            "http://localhost:3000/figure.svg",
            "http://127.0.0.1:8080/chart.png",
            "http://[::1]:8000/diagram.jpg",
            "https://localhost/secure.png",
        ] {
            assert!(
                validate_reader_image_url(allowed).is_ok(),
                "expected {allowed} to be allowed"
            );
        }

        for blocked in [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:image/png;base64,AAAA",
            "http://example.com/unencrypted.png",
            "https://10.0.0.1/internal.png",
            "https://192.168.1.42/router.png",
            "https://172.16.0.5/private.png",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/cgnat.png",
            "https://[fe80::1]/link-local.png",
            "https://[fc00::1]/ula.png",
            "https://[::ffff:10.0.0.2]/mapped.png",
            "https://metadata.google.internal/computeMetadata/v1/",
            "https://printer.local/logo.png",
        ] {
            assert!(
                validate_reader_image_url(blocked).is_err(),
                "expected {blocked} to be rejected"
            );
        }

        for sample in [
            b"".as_slice(),
            b"a",
            b"ab",
            b"abc",
            b"abcd",
            &[0u8, 1, 2, 127, 128, 254, 255],
        ] {
            let enc = base64_encode(sample);
            assert_eq!(base64_decode(&enc, 64).as_deref(), Some(sample));
        }
        assert!(base64_decode("AAAA", 2).is_none());
        assert!(base64_decode("AA==extra", 64).is_none());
        assert!(base64_decode("!!!", 64).is_none());
    }
}

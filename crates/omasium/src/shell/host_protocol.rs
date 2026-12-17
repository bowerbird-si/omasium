//! Multi-tab IPC wire protocol shared between the GPUI shell host (`engine.rs`)
//! and the single shared `omasium-cef --live` helper process (`bin/omasium-cef/live.rs`).
//!
//! Kept free of GPUI, `omasium-core`, and `cef` imports so both binaries compile
//! against the exact same typed frames while leaving the legacy Phase 1/2
//! single-tab `--live` handshake 100% intact for `tests/gpu_accelerated_live.rs`
//! and keeping [`HelperMessage`] strictly backward compatible with existing
//! exhaustive callers in `web.rs`.

use omasium::{Control, Event, PageLayout, Route};
use serde::{Deserialize, Serialize};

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
    }

    #[test]
    fn host_commands_serialize_cleanly() {
        let cmds = vec![
            HostCommand::EnableExtendedEvents { enabled: true },
            HostCommand::SetViewPrivacy {
                view_id: 1,
                is_private: true,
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
        ];
        let mut buf = Vec::new();
        for cmd in &cmds {
            send(&mut buf, cmd).unwrap();
        }
        let mut slice = buf.as_slice();
        for _ in &cmds {
            let _: HostCommand = receive(&mut slice).unwrap();
        }
    }
}

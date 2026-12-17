//! Multi-tab IPC wire protocol shared between the GPUI shell host (`engine.rs`)
//! and the single shared `omasium-cef --live` helper process (`bin/omasium-cef/live.rs`).
//!
//! Kept free of GPUI, `omasium-core`, and `cef` imports so both binaries compile
//! against the exact same typed frames while leaving the legacy Phase 1/2
//! single-tab `--live` handshake 100% intact for `tests/gpu_accelerated_live.rs`.

use omasium::{Control, Event, PageLayout, Route};
use serde::{Deserialize, Serialize};

/// Environment flag set by the GPUI multi-tab shell when spawning `omasium-cef --live`.
/// When unset, `omasium-cef --live` runs the legacy single-tab handshake.
pub const MULTI_TAB_ENV: &str = "OMASIUM_MULTI_TAB";

/// Commands sent from the GPUI shell host to the shared `omasium-cef` helper.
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
}

/// Events emitted by the shared `omasium-cef` helper back to the GPUI shell host.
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

//! Native Omarchy-Themed GPUI Passkey Modal (`BWB-1691`, `docs/auth-extensions.md` §4.2–§4.3).
//!
//! Primary architecture: 100% integrated inside the active Omasium window over a
//! warm backdrop scrim (`440 px` card, `hairline` border, `card_shadow`) — NEVER
//! spawning a separate Chromium Views popup window by default.
//!
//! Security & privacy invariants:
//! - Strictly human-owner only (`omasium_webauthn::require_human_owner`).
//! - Automatically activates Private Step suspension on `broker_bridge` for the
//!   entire lifetime of the modal.
//! - Masked PIN buffer wipes raw UTF-8 bytes on clear/drop and NEVER leaks PIN
//!   characters or raw `FIDO:/...` QR secrets in `Debug`, `Display`, or logs.
//! - Renders the real ISO/IEC 18004 [`QrMatrix`] natively as snapped vector quads
//!   on a pure white `#ffffff` quiet zone with `#111111` modules so phone cameras
//!   scan reliably in both dark and light Omarchy themes.

use std::fmt;
use std::sync::atomic::{Ordering, compiler_fence};

use gpui::{
    AnyElement, Bounds, Context, FocusHandle, FontWeight, KeyDownEvent, Modifiers, MouseButton,
    MouseDownEvent, Role, canvas, div, fill, point, prelude::*, px, rgb, size,
};
use omasium_engine::ViewId;
use omasium_webauthn::{
    AuthenticatorTransport, Base64UrlBytes, CeremonyContext, CeremonyPhase, DiscoverableAccount,
    LinuxPasskeyEnvironment, MAX_PIN_UTF8_BYTES, MockAuthenticatorTransport,
    PublicKeyRequestOptions, QrMatrix, SensitivePin, TransportEvent, TransportKind,
    WebAuthnCeremony, WebAuthnError, WebAuthnRequest, check_linux_passkey_environment,
};

use crate::{Shell, Theme};

use super::host_protocol::HostCommand;
use super::icons::{Icon, icon_svg, keybind_tooltip};

/// Default logical width of the Passkey Modal card (`440 px`).
pub const PASSKEY_MODAL_WIDTH_PX: f32 = 440.0;

/// Target pixel dimension for the native vector QR symbol (exact integer cell multiple).
pub const PASSKEY_QR_TARGET_PX: f32 = 164.0;

/// Crisp high-contrast QR colors guaranteed phone-camera scannable in dark & light themes.
pub const QR_LIGHT_BG_RGB: u32 = 0xffffff;
pub const QR_DARK_MODULE_RGB: u32 = 0x111111;

/// Computed exact integer-snapped metrics for vector QR quad rendering in GPUI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QrRenderMetrics {
    pub total_modules: usize,
    pub cell_px: f32,
    pub canvas_px: f32,
    pub dark_run_count: usize,
}

/// Compute exact integer module pixel sizing for `matrix` so adjacent vector quads
/// never produce subpixel gaps or blurry edges on HiDPI Wayland displays.
#[must_use]
pub fn compute_qr_render_metrics(matrix: &QrMatrix, target_px: f32) -> QrRenderMetrics {
    let total_modules = matrix.size_with_quiet_zone().max(1);
    let cell_px = (target_px / total_modules as f32).floor().max(2.0);
    let canvas_px = cell_px * total_modules as f32;
    let dark_run_count = matrix.dark_module_runs(true).len();
    QrRenderMetrics {
        total_modules,
        cell_px,
        canvas_px,
        dark_run_count,
    }
}

/// Redacted, memory-wiped PIN buffer used exclusively inside `CeremonyPhase::PinRequired`.
///
/// Never exposes raw characters in `Debug`, `Display`, or logs, and scrubs heap
/// bytes before releasing memory.
#[derive(Default)]
pub struct MaskedPinBuffer {
    bytes: Vec<u8>,
}

impl MaskedPinBuffer {
    #[must_use]
    pub const fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    /// Number of Unicode scalar values currently entered (matches CTAP2 `minPinLength`).
    #[must_use]
    pub fn char_len(&self) -> usize {
        self.as_str().chars().count()
    }

    /// Current UTF-8 byte length (bounded by CTAP2 `MAX_PIN_UTF8_BYTES = 63`).
    #[cfg(test)]
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Masked bullet representation (`•`) safe to display in the GPUI modal UI.
    #[must_use]
    pub fn masked_bullets(&self) -> String {
        "•".repeat(self.char_len())
    }

    /// Append printable non-control characters while strictly respecting CTAP2's
    /// 63-byte UTF-8 maximum (`MAX_PIN_UTF8_BYTES`).
    pub fn push_str(&mut self, text: &str) -> bool {
        let mut changed = false;
        for ch in text.chars() {
            if ch.is_control() {
                continue;
            }
            let ch_len = ch.len_utf8();
            if self.bytes.len() + ch_len > MAX_PIN_UTF8_BYTES {
                break;
            }
            let mut enc = [0u8; 4];
            let slice = ch.encode_utf8(&mut enc);
            self.bytes.extend_from_slice(slice.as_bytes());
            changed = true;
        }
        changed
    }

    /// Delete the last Unicode scalar value and immediately scrub freed bytes.
    pub fn pop_char(&mut self) -> bool {
        let Some(last) = self.as_str().chars().next_back() else {
            return false;
        };
        let keep = self.bytes.len().saturating_sub(last.len_utf8());
        scrub_bytes(&mut self.bytes[keep..]);
        self.bytes.truncate(keep);
        true
    }

    /// Immediately wipe all stored PIN bytes from memory and reset to empty.
    pub fn clear(&mut self) {
        scrub_bytes(&mut self.bytes);
        self.bytes.clear();
    }

    /// Consume the buffered PIN into a zeroizing [`SensitivePin`] and wipe the buffer.
    #[must_use]
    pub fn take_sensitive_pin(&mut self) -> SensitivePin {
        let raw = self.as_str().to_owned();
        self.clear();
        SensitivePin::new(raw)
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes).unwrap_or("")
    }
}

impl Drop for MaskedPinBuffer {
    fn drop(&mut self) {
        self.clear();
    }
}

impl fmt::Debug for MaskedPinBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MaskedPinBuffer([REDACTED])")
    }
}

impl fmt::Display for MaskedPinBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

fn scrub_bytes(slice: &mut [u8]) {
    for byte in slice {
        // SAFETY: `byte` is a valid mutable reference to an initialized `u8`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Preview stages supported by owner-only `> Preview Passkey Modal` and `--preview-passkey[=<stage>]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PasskeyPreviewStage {
    #[default]
    ChoosingTransport,
    HybridConnecting,
    HybridAwaitingPhoneConfirmation,
    UsbTouchRequired,
    PinRequired,
    AccountSelection,
    Failed,
}

impl PasskeyPreviewStage {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "qr" | "choosing" | "choosing_transport" | "default" => {
                Some(Self::ChoosingTransport)
            }
            "connecting" | "hybrid_connecting" => Some(Self::HybridConnecting),
            "confirm" | "phone" | "hybrid_confirm" => Some(Self::HybridAwaitingPhoneConfirmation),
            "touch" | "usb" | "usb_touch" => Some(Self::UsbTouchRequired),
            "pin" | "pin_required" => Some(Self::PinRequired),
            "accounts" | "account" | "account_selection" => Some(Self::AccountSelection),
            "failed" | "error" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Active GPUI Passkey Modal session owned by [`Shell`].
pub struct PasskeyModalSession {
    request_id: Option<String>,
    view_id: Option<ViewId>,
    is_preview: bool,
    ceremony: WebAuthnCeremony,
    retry_context: Option<(CeremonyContext, WebAuthnRequest)>,
    pin_buffer: MaskedPinBuffer,
    selected_account: usize,
    reply_dispatched: bool,
}

impl PasskeyModalSession {
    /// Start a live WebAuthn ceremony backed by real Linux USB HID + Hybrid caBLE v2 transports.
    pub fn start_live(
        request_id: String,
        view_id: ViewId,
        ctx: CeremonyContext,
        request: WebAuthnRequest,
    ) -> Result<Self, WebAuthnError> {
        let retry_context = Some((ctx.clone(), request.clone()));
        let ceremony = WebAuthnCeremony::start_with_default_transports(ctx, request)?;
        Ok(Self {
            request_id: Some(request_id),
            view_id: Some(view_id),
            is_preview: false,
            ceremony,
            retry_context,
            pin_buffer: MaskedPinBuffer::new(),
            selected_account: 0,
            reply_dispatched: false,
        })
    }

    /// Start a WebAuthn ceremony with caller-supplied transports (tests & scripted flows).
    #[cfg(test)]
    pub fn start_with_transports(
        request_id: Option<String>,
        view_id: Option<ViewId>,
        ctx: CeremonyContext,
        request: WebAuthnRequest,
        usb_transport: Option<Box<dyn AuthenticatorTransport>>,
        hybrid_transport: Option<Box<dyn AuthenticatorTransport>>,
    ) -> Result<Self, WebAuthnError> {
        let retry_context = Some((ctx.clone(), request.clone()));
        let ceremony = WebAuthnCeremony::start(ctx, request, usb_transport, hybrid_transport)?;
        Ok(Self {
            request_id,
            view_id,
            is_preview: false,
            ceremony,
            retry_context,
            pin_buffer: MaskedPinBuffer::new(),
            selected_account: 0,
            reply_dispatched: false,
        })
    }

    /// Start an owner-only local preview of the GPUI Passkey Modal with a real
    /// FIDO CTAP 2.2 `QrMatrix` and live host diagnostics (`Ctrl+K` / `--preview-passkey`).
    pub fn start_preview(
        profile_name: impl Into<String>,
        is_private_window: bool,
        stage: PasskeyPreviewStage,
    ) -> Result<Self, WebAuthnError> {
        let profile = profile_name.into();
        let diagnostics = check_linux_passkey_environment();
        Self::start_preview_with_diagnostics(profile, is_private_window, stage, diagnostics)
    }

    /// Deterministic preview builder with injectable Linux environment diagnostics.
    pub fn start_preview_with_diagnostics(
        profile_name: impl Into<String>,
        is_private_window: bool,
        stage: PasskeyPreviewStage,
        diagnostics: LinuxPasskeyEnvironment,
    ) -> Result<Self, WebAuthnError> {
        let ctx = CeremonyContext::owner_top_level(profile_name, "https://github.com/login")
            .with_private_window(is_private_window)
            .with_diagnostics(diagnostics);
        let request = WebAuthnRequest::Get(PublicKeyRequestOptions {
            challenge: Base64UrlBytes::new(vec![0x42; 32]),
            timeout: Some(60_000),
            rp_id: Some("github.com".to_owned()),
            allow_credentials: Vec::new(),
            user_verification: Default::default(),
            hints: Vec::new(),
            extensions: None,
        });

        let (usb, hybrid): (
            Box<dyn AuthenticatorTransport>,
            Box<dyn AuthenticatorTransport>,
        ) = match stage {
            PasskeyPreviewStage::ChoosingTransport => {
                let (u, _) = MockAuthenticatorTransport::idle(TransportKind::UsbHid);
                let (h, _) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);
                (Box::new(u), Box::new(h))
            }
            PasskeyPreviewStage::HybridConnecting => {
                let (u, _) = MockAuthenticatorTransport::idle(TransportKind::UsbHid);
                let (h, _) = MockAuthenticatorTransport::scripted(
                    TransportKind::HybridCable,
                    [TransportEvent::HybridBluetoothConnecting],
                );
                (Box::new(u), Box::new(h))
            }
            PasskeyPreviewStage::HybridAwaitingPhoneConfirmation => {
                let (u, _) = MockAuthenticatorTransport::idle(TransportKind::UsbHid);
                let (h, _) = MockAuthenticatorTransport::scripted(
                    TransportKind::HybridCable,
                    [TransportEvent::HybridAwaitingPhoneConfirmation],
                );
                (Box::new(u), Box::new(h))
            }
            PasskeyPreviewStage::UsbTouchRequired => {
                let (u, _) = MockAuthenticatorTransport::scripted(
                    TransportKind::UsbHid,
                    [TransportEvent::UsbTouchRequired {
                        device_name: Some("YubiKey 5C NFC".to_owned()),
                    }],
                );
                let (h, _) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);
                (Box::new(u), Box::new(h))
            }
            PasskeyPreviewStage::PinRequired => {
                let (u, _) = MockAuthenticatorTransport::usb_pin_challenge(
                    "YubiKey 5C NFC",
                    SensitivePin::new("246810"),
                    2,
                    4,
                    Base64UrlBytes::new(b"preview-cred-pin".to_vec()),
                    Some(Base64UrlBytes::new(b"preview-user".to_vec())),
                );
                let (h, _) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);
                (Box::new(u), Box::new(h))
            }
            PasskeyPreviewStage::AccountSelection => {
                let accounts = vec![
                    DiscoverableAccount {
                        credential_id: Base64UrlBytes::new(b"acct-primary".to_vec()),
                        user_id: Base64UrlBytes::new(b"user-primary".to_vec()),
                        user_name: "ruttydm".to_owned(),
                        display_name: Some("Daan Rutten".to_owned()),
                        rp_id: "github.com".to_owned(),
                    },
                    DiscoverableAccount {
                        credential_id: Base64UrlBytes::new(b"acct-studio".to_vec()),
                        user_id: Base64UrlBytes::new(b"user-studio".to_vec()),
                        user_name: "studio@nomad.watch".to_owned(),
                        display_name: Some("Nomad Studio".to_owned()),
                        rp_id: "github.com".to_owned(),
                    },
                ];
                let (u, _) =
                    MockAuthenticatorTransport::usb_account_chooser("YubiKey 5C NFC", accounts);
                let (h, _) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);
                (Box::new(u), Box::new(h))
            }
            PasskeyPreviewStage::Failed => {
                let (u, _) = MockAuthenticatorTransport::scripted(
                    TransportKind::UsbHid,
                    [TransportEvent::Failed(WebAuthnError::Timeout)],
                );
                let (h, _) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);
                (Box::new(u), Box::new(h))
            }
        };

        let retry_context = Some((ctx.clone(), request.clone()));
        let mut ceremony = WebAuthnCeremony::start(ctx, request, Some(usb), Some(hybrid))?;
        match stage {
            PasskeyPreviewStage::ChoosingTransport => {}
            PasskeyPreviewStage::AccountSelection => {
                // `usb_account_chooser` transitions `UsbTouchRequired` -> `AccountSelectionRequired`.
                let _ = ceremony.poll();
                let _ = ceremony.poll();
            }
            _ => {
                let _ = ceremony.poll();
            }
        }
        Ok(Self {
            request_id: None,
            view_id: None,
            is_preview: true,
            ceremony,
            retry_context,
            pin_buffer: MaskedPinBuffer::new(),
            selected_account: 0,
            reply_dispatched: false,
        })
    }

    #[cfg(test)]
    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }

    #[must_use]
    pub const fn view_id(&self) -> Option<ViewId> {
        self.view_id
    }

    #[must_use]
    pub const fn is_preview(&self) -> bool {
        self.is_preview
    }

    #[cfg(test)]
    #[must_use]
    pub fn ceremony(&self) -> &WebAuthnCeremony {
        &self.ceremony
    }

    #[must_use]
    pub fn phase(&self) -> &CeremonyPhase {
        self.ceremony.phase()
    }

    #[must_use]
    pub fn pin_buffer(&self) -> &MaskedPinBuffer {
        &self.pin_buffer
    }

    #[must_use]
    pub const fn selected_account(&self) -> usize {
        self.selected_account
    }

    #[must_use]
    pub fn is_private_step_active(&self) -> bool {
        self.ceremony.boundary().private_step_active
    }

    /// True if a live ceremony belongs to `(view_id, request_id)`.
    #[must_use]
    pub fn matches_request(&self, view_id: ViewId, request_id: &str) -> bool {
        self.view_id == Some(view_id) && self.request_id.as_deref() == Some(request_id)
    }

    /// Poll authenticator transports once; returns `(should_close_modal, optional_host_command)`.
    pub fn poll(&mut self) -> (bool, Option<HostCommand>) {
        let phase = self.ceremony.poll().clone();
        match phase {
            CeremonyPhase::Completed(ref resp) => {
                self.pin_buffer.clear();
                let cmd = self.take_resolve_command(resp);
                (true, cmd)
            }
            CeremonyPhase::Cancelled => {
                self.pin_buffer.clear();
                let cmd = self.take_reject_command(&WebAuthnError::Cancelled);
                (true, cmd)
            }
            CeremonyPhase::FallbackToChromium => {
                self.pin_buffer.clear();
                let cmd = self.take_fallback_command();
                (true, cmd)
            }
            CeremonyPhase::Failed(_) => {
                // Keep the modal visible in `Failed` phase so the human can read the
                // calm error, retry, or click "Use Chromium dialog…".
                self.pin_buffer.clear();
                (false, None)
            }
            CeremonyPhase::AccountSelection { ref accounts } => {
                if !accounts.is_empty() {
                    self.selected_account = self.selected_account.min(accounts.len() - 1);
                } else {
                    self.selected_account = 0;
                }
                (false, None)
            }
            _ => (false, None),
        }
    }

    /// Append text to the masked PIN buffer while in `PinRequired`.
    pub fn push_pin_text(&mut self, text: &str) -> bool {
        if !matches!(self.ceremony.phase(), CeremonyPhase::PinRequired { .. }) {
            return false;
        }
        self.pin_buffer.push_str(text)
    }

    /// Delete one character from the masked PIN buffer while in `PinRequired`.
    pub fn pop_pin_char(&mut self) -> bool {
        if !matches!(self.ceremony.phase(), CeremonyPhase::PinRequired { .. }) {
            return false;
        }
        self.pin_buffer.pop_char()
    }

    /// Clear the masked PIN buffer while in `PinRequired`.
    pub fn clear_pin(&mut self) {
        self.pin_buffer.clear();
    }

    /// Submit the entered masked PIN into `WebAuthnCeremony::submit_pin`.
    /// Returns `(should_close_modal, optional_host_command)`.
    pub fn submit_pin(&mut self) -> (bool, Option<HostCommand>) {
        if !matches!(self.ceremony.phase(), CeremonyPhase::PinRequired { .. }) {
            return (false, None);
        }
        let pin = self.pin_buffer.take_sensitive_pin();
        if let Err(err) = self.ceremony.submit_pin(pin) {
            let _ = err;
        }
        self.poll()
    }

    /// Move selection up or down in `AccountSelection`.
    pub fn step_account(&mut self, reverse: bool) -> bool {
        let CeremonyPhase::AccountSelection { accounts } = self.ceremony.phase() else {
            return false;
        };
        if accounts.is_empty() {
            self.selected_account = 0;
            return false;
        }
        let count = accounts.len();
        let current = self.selected_account.min(count - 1);
        self.selected_account = (current + if reverse { count - 1 } else { 1 }) % count;
        true
    }

    /// Select an explicit account row by index and confirm it.
    pub fn select_account_index(&mut self, index: usize) -> (bool, Option<HostCommand>) {
        let cred_id = match self.ceremony.phase() {
            CeremonyPhase::AccountSelection { accounts } => {
                accounts.get(index).map(|acct| acct.credential_id.clone())
            }
            _ => None,
        };
        let Some(cred_id) = cred_id else {
            return (false, None);
        };
        self.selected_account = index;
        if let Err(err) = self.ceremony.select_account(&cred_id) {
            let _ = err;
        }
        self.poll()
    }

    /// Confirm whichever account row is currently highlighted in `AccountSelection`.
    pub fn confirm_selected_account(&mut self) -> (bool, Option<HostCommand>) {
        self.select_account_index(self.selected_account)
    }

    /// Cancel the ceremony when the human presses `Esc`, clicks close, or clicks Cancel.
    pub fn cancel_by_user(&mut self) -> Option<HostCommand> {
        self.pin_buffer.clear();
        let err = match self.ceremony.phase() {
            CeremonyPhase::Failed(err) => err.clone(),
            _ => {
                let _ = self.ceremony.cancel();
                WebAuthnError::Cancelled
            }
        };
        let _ = self.ceremony.acknowledge_private_step_resume();
        self.take_reject_command(&err)
    }

    /// Abort the ceremony when the page fires `AbortSignal`, navigates, or closes its view.
    pub fn abort_by_page(&mut self) {
        self.pin_buffer.clear();
        let _ = self.ceremony.abort_by_signal();
        let _ = self.ceremony.acknowledge_private_step_resume();
        self.reply_dispatched = true;
    }

    /// Explicit human click on `"Use Chromium dialog…"` escape hatch.
    pub fn request_chromium_fallback(&mut self) -> Option<HostCommand> {
        self.pin_buffer.clear();
        let _ = self.ceremony.request_chromium_fallback();
        let _ = self.ceremony.acknowledge_private_step_resume();
        self.take_fallback_command()
    }

    /// Restart a failed ceremony cleanly in place (re-using the same pending `request_id`).
    pub fn retry(&mut self) -> Result<(), WebAuthnError> {
        self.pin_buffer.clear();
        self.selected_account = 0;
        if self.is_preview {
            let profile = self.ceremony.boundary().profile_name.clone();
            let is_private = self.ceremony.modal_view_model().is_private_window;
            let diag = self.ceremony.diagnostics().clone();
            let fresh = Self::start_preview_with_diagnostics(
                profile,
                is_private,
                PasskeyPreviewStage::ChoosingTransport,
                diag,
            )?;
            self.ceremony = fresh.ceremony;
            self.reply_dispatched = false;
            return Ok(());
        }
        let Some((ctx, req)) = self.retry_context.clone() else {
            return Err(WebAuthnError::InvalidState {
                reason: "no ceremony context available to retry".to_owned(),
            });
        };
        self.ceremony = WebAuthnCeremony::start_with_default_transports(ctx, req)?;
        self.reply_dispatched = false;
        Ok(())
    }

    /// Acknowledge Private Step resume when closing after completion/cancel/fallback.
    pub fn acknowledge_private_step_resume(&mut self) {
        let _ = self.ceremony.acknowledge_private_step_resume();
    }

    fn take_resolve_command(
        &mut self,
        response: &omasium_webauthn::WebAuthnResponse,
    ) -> Option<HostCommand> {
        if self.reply_dispatched {
            return None;
        }
        self.reply_dispatched = true;
        let (request_id, view_id) = (self.request_id.clone()?, self.view_id?);
        let response_json = serde_json::to_string(response).ok()?;
        Some(HostCommand::WebAuthnResolve {
            request_id,
            view_id: view_id.raw(),
            response_json,
        })
    }

    fn take_reject_command(&mut self, err: &WebAuthnError) -> Option<HostCommand> {
        if self.reply_dispatched {
            return None;
        }
        self.reply_dispatched = true;
        let (request_id, view_id) = (self.request_id.clone()?, self.view_id?);
        Some(HostCommand::WebAuthnReject {
            request_id,
            view_id: view_id.raw(),
            dom_error_name: err.dom_exception_name().to_owned(),
            message: err.to_string(),
        })
    }

    fn take_fallback_command(&mut self) -> Option<HostCommand> {
        if self.reply_dispatched {
            return None;
        }
        self.reply_dispatched = true;
        let (request_id, view_id) = (self.request_id.clone()?, self.view_id?);
        Some(HostCommand::WebAuthnFallbackToChromium {
            request_id,
            view_id: view_id.raw(),
        })
    }
}

impl fmt::Debug for PasskeyModalSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasskeyModalSession")
            .field("request_id", &self.request_id)
            .field("view_id", &self.view_id)
            .field("is_preview", &self.is_preview)
            .field("ceremony", &self.ceremony)
            .field("pin_buffer", &self.pin_buffer)
            .field("selected_account", &self.selected_account)
            .field("reply_dispatched", &self.reply_dispatched)
            .finish()
    }
}

/// Render the native Omarchy-themed GPUI Passkey Modal inside the active Omasium window.
pub fn render_passkey_modal(
    session: &PasskeyModalSession,
    modal_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let vm = session.ceremony.modal_view_model();
    let hover_bg = theme.hover_fill();
    let header_title = vm.header_title;
    let rp_id = vm.rp_id.to_owned();
    let profile_name = vm.profile_name.to_owned();
    let is_private_window = vm.is_private_window;
    let show_fallback = vm.can_fallback_to_chromium || matches!(vm.phase, CeremonyPhase::Failed(_));

    let body: AnyElement = match vm.phase {
        CeremonyPhase::ChoosingTransport {
            qr,
            usb_listening,
            hybrid_ready,
        } => render_choosing_transport_body(
            &qr.qr_matrix,
            *usb_listening,
            *hybrid_ready,
            session.ceremony.diagnostics(),
            vm.footer_diagnostic.as_deref(),
            theme,
        ),
        CeremonyPhase::HybridConnecting => render_hybrid_progress_body(&rp_id, false, theme),
        CeremonyPhase::HybridAwaitingPhoneConfirmation => {
            render_hybrid_progress_body(&rp_id, true, theme)
        }
        CeremonyPhase::UsbTouchRequired { device_name } => {
            render_usb_touch_body(&rp_id, device_name.as_deref(), theme)
        }
        CeremonyPhase::PinRequired {
            retries_remaining,
            last_error,
            min_pin_length,
        } => render_pin_required_body(
            session.pin_buffer(),
            *retries_remaining,
            last_error.as_deref(),
            *min_pin_length,
            theme,
            cx,
        ),
        CeremonyPhase::AccountSelection { accounts } => {
            render_account_selection_body(&rp_id, accounts, session.selected_account(), theme, cx)
        }
        CeremonyPhase::Failed(err) => render_failed_body(header_title, err, theme, cx),
        CeremonyPhase::Completed(_) => render_transient_status_body(
            Icon::Check,
            theme.success,
            "Passkey confirmed",
            &format!("Completing sign-in for {rp_id}…"),
            theme,
        ),
        CeremonyPhase::Cancelled => render_transient_status_body(
            Icon::Close,
            theme.muted,
            "Passkey cancelled",
            "Closing passkey prompt…",
            theme,
        ),
        CeremonyPhase::FallbackToChromium => render_transient_status_body(
            Icon::ExternalLink,
            theme.accent,
            "Switching to Chromium dialog…",
            "Handing this request to Chromium's WebAuthn dialog.",
            theme,
        ),
    };

    div()
        .id("passkey-modal")
        .role(Role::Dialog)
        .aria_label(header_title)
        .a11y_synthetic_children(|builder| {
            builder.parent_node().set_modal();
        })
        .track_focus(modal_focus)
        .w(px(PASSKEY_MODAL_WIDTH_PX))
        .max_w_full()
        .rounded(px(10.))
        .overflow_hidden()
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
        .flex()
        .flex_col()
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            if this.handle_passkey_modal_key_down(event, window, cx) {
                cx.stop_propagation();
            }
        }))
        // Header
        .child(
            div()
                .px(px(18.))
                .py(px(14.))
                .border_b_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex_none()
                                .w(px(34.))
                                .h(px(34.))
                                .rounded(px(8.))
                                .bg(rgb(theme.wash))
                                .border_1()
                                .border_color(rgb(theme.hairline))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon_svg(Icon::Key, 17., theme.accent)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .id("passkey-modal-heading")
                                        .role(Role::Heading)
                                        .aria_label(header_title)
                                        .text_size(px(theme.text_title()))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme.foreground))
                                        .child(header_title),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(icon_svg(Icon::Lock, 11., theme.accent))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .font_family(theme.font_mono.clone())
                                                .text_size(px(theme.text_meta()))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.foreground))
                                                .child(rp_id),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .px(px(6.))
                                                .py(px(1.))
                                                .rounded(px(4.))
                                                .bg(rgb(theme.wash))
                                                .border_1()
                                                .border_color(rgb(theme.hairline))
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.secondary))
                                                .child(profile_name),
                                        )
                                        .when(is_private_window, |row| {
                                            row.child(
                                                div()
                                                    .flex_none()
                                                    .px(px(6.))
                                                    .py(px(1.))
                                                    .rounded(px(4.))
                                                    .bg(rgb(theme.field))
                                                    .border_1()
                                                    .border_color(rgb(theme.warning))
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(theme.warning))
                                                    .child("Private"),
                                            )
                                        }),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("passkey-modal-close")
                        .role(Role::Button)
                        .aria_label("Cancel passkey ceremony")
                        .cursor_pointer()
                        .flex_none()
                        .h(px(26.))
                        .px(px(7.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .tooltip(keybind_tooltip("Cancel passkey", Some("Esc"), theme))
                        .on_any_mouse_down(cx.listener(
                            |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                if event.button == MouseButton::Left {
                                    this.cancel_passkey_modal(window, cx);
                                }
                            },
                        ))
                        .child(
                            div()
                                .font_family(theme.font_mono.clone())
                                .text_size(px(10.))
                                .text_color(rgb(theme.muted))
                                .child("Esc"),
                        )
                        .child(icon_svg(Icon::Close, 13., theme.muted)),
                ),
        )
        // Body
        .child(div().p(px(18.)).flex().flex_col().gap(px(12.)).child(body))
        // Footer: Private Step badge + quiet "Use Chromium dialog…" escape hatch
        .child(
            div()
                .px(px(18.))
                .py(px(11.))
                .bg(rgb(theme.field))
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(icon_svg(Icon::Lock, 12., theme.muted))
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child("Private Step · agents paused"),
                        ),
                )
                .when(show_fallback, |footer| {
                    let accent = theme.accent;
                    let wash = theme.wash;
                    footer.child(
                        div()
                            .id("passkey-fallback-chromium")
                            .role(Role::Button)
                            .aria_label("Use Chromium dialog")
                            .cursor_pointer()
                            .px(px(9.))
                            .py(px(4.))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .bg(rgb(theme.background))
                            .text_size(px(theme.text_meta()))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(accent))
                            .hover(move |s| s.bg(rgb(wash)))
                            .tooltip(keybind_tooltip(
                                "Native CTAP2/BlueZ is experimental — switch immediately to Chromium's WebAuthn dialog",
                                None,
                                theme,
                            ))
                            .on_any_mouse_down(cx.listener(
                                |this, event: &MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    if event.button == MouseButton::Left {
                                        this.fallback_passkey_to_chromium(window, cx);
                                    }
                                },
                            ))
                            .child("Use Chromium dialog…"),
                    )
                }),
        )
        .into_any_element()
}

fn render_vector_qr(matrix: &QrMatrix, theme: &Theme) -> AnyElement {
    let metrics = compute_qr_render_metrics(matrix, PASSKEY_QR_TARGET_PX);
    let runs = matrix.dark_module_runs(true);
    let cell_px = metrics.cell_px;
    let canvas_px = metrics.canvas_px;

    div()
        .id("passkey-hybrid-qr")
        .flex_none()
        .p(px(5.))
        .rounded(px(8.))
        .bg(rgb(QR_LIGHT_BG_RGB))
        .border_1()
        .border_color(rgb(theme.hairline))
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    window.paint_quad(fill(bounds, rgb(QR_LIGHT_BG_RGB)));
                    let origin_x = f32::from(bounds.origin.x).round();
                    let origin_y = f32::from(bounds.origin.y).round();
                    for run in &runs {
                        let rx = origin_x + (run.x as f32) * cell_px;
                        let ry = origin_y + (run.y as f32) * cell_px;
                        let rw = (run.width as f32) * cell_px;
                        window.paint_quad(fill(
                            Bounds::new(point(px(rx), px(ry)), size(px(rw), px(cell_px))),
                            rgb(QR_DARK_MODULE_RGB),
                        ));
                    }
                },
            )
            .w(px(canvas_px))
            .h(px(canvas_px)),
        )
        .into_any_element()
}

fn render_choosing_transport_body(
    qr_matrix: &QrMatrix,
    usb_listening: bool,
    hybrid_ready: bool,
    diagnostics: &LinuxPasskeyEnvironment,
    footer_diagnostic: Option<&str>,
    theme: &Theme,
) -> AnyElement {
    let bt_dot_color = if hybrid_ready {
        theme.success
    } else {
        theme.warning
    };
    let bt_status_label = if hybrid_ready {
        "Bluetooth ready"
    } else if diagnostics.bluetooth_controllers.is_empty() {
        "No Bluetooth adapter"
    } else if !diagnostics.bluetoothd_running {
        "BlueZ service off"
    } else {
        "Bluetooth unavailable"
    };

    let detected_usb_name = diagnostics
        .accessible_fido_devices()
        .next()
        .map(|d| d.device_name.clone().unwrap_or_else(|| d.name.clone()));

    let (usb_subtitle, usb_subtitle_color) = if let Some(ref name) = detected_usb_name {
        (format!("{name} detected — touch to continue"), theme.accent)
    } else if usb_listening {
        (
            "Listening for USB / NFC FIDO2 keys (hidraw)".to_owned(),
            theme.muted,
        )
    } else {
        (
            "USB security key listener unavailable".to_owned(),
            theme.muted,
        )
    };

    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        // 1. Phone or Tablet (Hybrid / caBLE v2) vector QR card
        .child(
            div()
                .p(px(14.))
                .rounded(px(8.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .gap(px(16.))
                .child(render_vector_qr(qr_matrix, theme))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(7.))
                                .child(icon_svg(Icon::Phone, 15., theme.accent))
                                .child(
                                    div()
                                        .text_size(px(theme.text_ui()))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme.foreground))
                                        .child("Phone or tablet"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(theme.text_ui()))
                                .text_color(rgb(theme.foreground))
                                .child("Scan with your phone camera"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child("Use a passkey saved on iPhone, Android, or tablet."),
                        )
                        .child(
                            div()
                                .pt(px(2.))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(rgb(bt_dot_color)),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.secondary))
                                        .child(bt_status_label),
                                ),
                        ),
                ),
        )
        // 2. Concurrent USB / NFC Security Key (`hidraw` CTAP2) card
        .child(
            div()
                .px(px(14.))
                .py(px(11.))
                .rounded(px(8.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(if detected_usb_name.is_some() {
                    theme.accent
                } else {
                    theme.hairline
                }))
                .flex()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .flex_none()
                        .w(px(30.))
                        .h(px(30.))
                        .rounded(px(7.))
                        .bg(rgb(theme.wash))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon_svg(Icon::UsbKey, 15., theme.accent)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(theme.text_ui()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .child("Or plug in & touch your security key"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(usb_subtitle_color))
                                .child(usb_subtitle),
                        ),
                ),
        )
        // 3. Calm 1-line Arch/Omarchy hidraw / BlueZ diagnostic remediation notice if needed
        .when_some(footer_diagnostic, |col, notice| {
            col.child(
                div()
                    .px(px(11.))
                    .py(px(8.))
                    .rounded(px(6.))
                    .bg(rgb(theme.field))
                    .border_1()
                    .border_color(rgb(theme.hairline))
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .child(div().pt(px(1.)).flex_none().child(icon_svg(
                        Icon::Alert,
                        13.,
                        theme.warning,
                    )))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(rgb(theme.secondary))
                            .child(notice.to_owned()),
                    ),
            )
        })
        .into_any_element()
}

fn render_hybrid_progress_body(
    rp_id: &str,
    awaiting_confirmation: bool,
    theme: &Theme,
) -> AnyElement {
    let step1_done = awaiting_confirmation;
    let headline = if awaiting_confirmation {
        "Confirm on your phone"
    } else {
        "Connecting over Bluetooth…"
    };

    div()
        .p(px(16.))
        .rounded(px(8.))
        .bg(rgb(theme.field))
        .border_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .w(px(32.))
                        .h(px(32.))
                        .rounded_full()
                        .bg(rgb(theme.wash))
                        .border_1()
                        .border_color(rgb(theme.accent))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon_svg(Icon::Phone, 16., theme.accent)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(theme.text_title()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child(headline),
                        )
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child(format!("Verifying passkey for {rp_id}")),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(progress_step_row(
                    "Connecting over Bluetooth…",
                    step1_done,
                    !step1_done,
                    theme,
                ))
                .child(progress_step_row(
                    "Confirm on your phone",
                    false,
                    awaiting_confirmation,
                    theme,
                )),
        )
        .into_any_element()
}

fn progress_step_row(label: &str, done: bool, active: bool, theme: &Theme) -> AnyElement {
    let text_color = if active {
        theme.foreground
    } else if done {
        theme.secondary
    } else {
        theme.muted
    };

    div()
        .px(px(10.))
        .py(px(8.))
        .rounded(px(6.))
        .when(active, |el| {
            el.bg(rgb(theme.wash))
                .border_1()
                .border_color(rgb(theme.accent))
        })
        .when(!active, |el| {
            el.bg(rgb(theme.background))
                .border_1()
                .border_color(rgb(theme.hairline))
        })
        .flex()
        .items_center()
        .gap(px(9.))
        .child(
            div()
                .w(px(16.))
                .h(px(16.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .when(done, |el| {
                    el.child(icon_svg(Icon::Check, 13., theme.success))
                })
                .when(!done, |el| {
                    el.child(div().w(px(7.)).h(px(7.)).rounded_full().bg(rgb(if active {
                        theme.accent
                    } else {
                        theme.border
                    })))
                }),
        )
        .child(
            div()
                .text_size(px(theme.text_ui()))
                .when(active, |t| t.font_weight(FontWeight::MEDIUM))
                .text_color(rgb(text_color))
                .child(label.to_owned()),
        )
        .into_any_element()
}

fn render_usb_touch_body(rp_id: &str, device_name: Option<&str>, theme: &Theme) -> AnyElement {
    let device = device_name.unwrap_or("USB / NFC security key");

    div()
        .p(px(20.))
        .rounded(px(8.))
        .bg(rgb(theme.wash))
        .border_1()
        .border_color(rgb(theme.accent))
        .flex()
        .flex_col()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .w(px(46.))
                .h(px(46.))
                .rounded_full()
                .bg(rgb(theme.background))
                .border_2()
                .border_color(rgb(theme.accent))
                .flex()
                .items_center()
                .justify_center()
                .child(icon_svg(Icon::UsbKey, 22., theme.accent)),
        )
        .child(
            div()
                .text_size(px(theme.text_title()))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme.foreground))
                .child("Touch your security key"),
        )
        .child(
            div()
                .text_size(px(theme.text_ui()))
                .text_color(rgb(theme.secondary))
                .child(device.to_owned()),
        )
        .child(
            div()
                .px(px(10.))
                .py(px(4.))
                .rounded(px(5.))
                .bg(rgb(theme.background))
                .border_1()
                .border_color(rgb(theme.hairline))
                .font_family(theme.font_mono.clone())
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child(format!("Confirming passkey for {rp_id}")),
        )
        .into_any_element()
}

fn render_pin_required_body(
    pin_buffer: &MaskedPinBuffer,
    retries_remaining: Option<u8>,
    last_error: Option<&str>,
    min_pin_length: usize,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let bullets = pin_buffer.masked_bullets();
    let is_empty = pin_buffer.is_empty();
    let retries_badge = retries_remaining.map(|retries| {
        let color = if retries <= 1 {
            theme.danger
        } else if retries <= 2 {
            theme.warning
        } else {
            theme.muted
        };
        let suffix = if retries == 1 { "attempt" } else { "attempts" };
        (format!("{retries} {suffix} remaining"), color)
    });

    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .child(icon_svg(Icon::Lock, 14., theme.accent))
                        .child(
                            div()
                                .text_size(px(theme.text_ui()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child("Enter security key PIN"),
                        ),
                )
                .when_some(retries_badge, |row, (label, color)| {
                    row.child(
                        div()
                            .id("passkey-pin-retries")
                            .text_size(px(theme.text_meta()))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(color))
                            .child(label),
                    )
                }),
        )
        .child(
            div()
                .id("passkey-pin-input")
                .role(Role::TextInput)
                .aria_label("Security key PIN")
                .h(px(38.))
                .px(px(12.))
                .rounded(px(6.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(if last_error.is_some() {
                    theme.danger
                } else {
                    theme.accent
                }))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .when(is_empty, |el| {
                            el.child(
                                div()
                                    .text_size(px(theme.text_ui()))
                                    .text_color(rgb(theme.muted))
                                    .child(format!("Enter PIN (min {min_pin_length} characters)")),
                            )
                        })
                        .when(!is_empty, |el| {
                            el.child(
                                div()
                                    .truncate()
                                    .text_size(px(16.))
                                    .text_color(rgb(theme.foreground))
                                    .child(bullets),
                            )
                            .child(div().w(px(2.)).h(px(16.)).bg(rgb(theme.accent)))
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(10.5))
                        .text_color(rgb(theme.muted))
                        .child("Enter ↵"),
                ),
        )
        .when_some(last_error, |col, msg| {
            col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(icon_svg(Icon::Alert, 13., theme.danger))
                    .child(
                        div()
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.danger))
                            .child(msg.to_owned()),
                    ),
            )
        })
        .child(
            div()
                .pt(px(4.))
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.))
                .child(
                    div()
                        .id("passkey-pin-cancel")
                        .role(Role::Button)
                        .aria_label("Cancel PIN entry")
                        .cursor_pointer()
                        .px(px(12.))
                        .py(px(6.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                        .on_any_mouse_down(cx.listener(
                            |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                if event.button == MouseButton::Left {
                                    this.cancel_passkey_modal(window, cx);
                                }
                            },
                        ))
                        .child("Cancel"),
                )
                .child(
                    div()
                        .id("passkey-pin-submit")
                        .role(Role::Button)
                        .aria_label("Submit security key PIN")
                        .cursor_pointer()
                        .px(px(14.))
                        .py(px(6.))
                        .rounded(px(5.))
                        .bg(rgb(theme.wash))
                        .border_1()
                        .border_color(rgb(theme.accent))
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.accent))
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .on_any_mouse_down(cx.listener(
                            |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                if event.button == MouseButton::Left {
                                    this.submit_passkey_pin(window, cx);
                                }
                            },
                        ))
                        .child("Continue"),
                ),
        )
        .into_any_element()
}

fn render_account_selection_body(
    rp_id: &str,
    accounts: &[DiscoverableAccount],
    selected: usize,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let clamped_selected = if accounts.is_empty() {
        0
    } else {
        selected.min(accounts.len() - 1)
    };

    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.muted))
                        .child(format!("Choose a passkey for {rp_id}")),
                )
                .child(
                    div()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(10.))
                        .text_color(rgb(theme.muted))
                        .child("↑ ↓ · Enter"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .children(accounts.iter().enumerate().map(|(idx, acct)| {
                    let is_selected = idx == clamped_selected;
                    let primary = acct
                        .display_name
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&acct.user_name)
                        .to_owned();
                    let secondary = format!("{} · {}", acct.user_name, acct.rp_id);

                    div()
                        .id(("passkey-account-row", idx))
                        .role(Role::Button)
                        .aria_label(format!("Sign in as {primary}"))
                        .relative()
                        .cursor_pointer()
                        .rounded(px(6.))
                        .overflow_hidden()
                        .pl(px(12.))
                        .pr(px(10.))
                        .py(px(9.))
                        .border_1()
                        .border_color(rgb(if is_selected {
                            theme.hairline
                        } else {
                            theme.background
                        }))
                        .when(is_selected, |row| row.bg(rgb(theme.wash)))
                        .when(!is_selected, |row| {
                            row.bg(rgb(theme.field)).hover(move |s| s.bg(rgb(hover_bg)))
                        })
                        .on_any_mouse_down(cx.listener(
                            move |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                if event.button == MouseButton::Left {
                                    this.select_passkey_account(idx, window, cx);
                                }
                            },
                        ))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .when(is_selected, |row| {
                            row.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(px(3.))
                                    .bg(rgb(theme.accent)),
                            )
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(28.))
                                        .h(px(28.))
                                        .rounded_full()
                                        .bg(rgb(theme.background))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(icon_svg(
                                            Icon::User,
                                            14.,
                                            if is_selected {
                                                theme.accent
                                            } else {
                                                theme.muted
                                            },
                                        )),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(px(1.))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(theme.text_ui()))
                                                .font_weight(if is_selected {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                })
                                                .text_color(rgb(theme.foreground))
                                                .child(primary),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(theme.text_meta()))
                                                .text_color(rgb(theme.muted))
                                                .child(secondary),
                                        ),
                                ),
                        )
                        .when(is_selected, |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .font_family(theme.font_mono.clone())
                                    .text_size(px(10.5))
                                    .text_color(rgb(theme.accent))
                                    .child("Sign in ↵"),
                            )
                        })
                })),
        )
        .into_any_element()
}

fn render_failed_body(
    header_title: &str,
    err: &WebAuthnError,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let heading = if header_title.starts_with("Create") {
        "Couldn't create passkey"
    } else {
        "Couldn't sign in with passkey"
    };

    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .p(px(14.))
                .rounded(px(8.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.danger))
                .flex()
                .items_start()
                .gap(px(10.))
                .child(
                    div()
                        .pt(px(1.))
                        .flex_none()
                        .child(icon_svg(Icon::Alert, 16., theme.danger)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(theme.text_ui()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child(heading),
                        )
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.secondary))
                                .child(err.to_string()),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.))
                .child(
                    div()
                        .id("passkey-failed-close")
                        .role(Role::Button)
                        .aria_label("Close passkey error")
                        .cursor_pointer()
                        .px(px(12.))
                        .py(px(6.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
                        .on_any_mouse_down(cx.listener(
                            |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                if event.button == MouseButton::Left {
                                    this.cancel_passkey_modal(window, cx);
                                }
                            },
                        ))
                        .child("Close"),
                )
                .child(
                    div()
                        .id("passkey-failed-retry")
                        .role(Role::Button)
                        .aria_label("Try passkey again")
                        .cursor_pointer()
                        .px(px(14.))
                        .py(px(6.))
                        .rounded(px(5.))
                        .bg(rgb(theme.wash))
                        .border_1()
                        .border_color(rgb(theme.accent))
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.accent))
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .on_any_mouse_down(cx.listener(
                            |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                if event.button == MouseButton::Left {
                                    this.retry_passkey_modal(window, cx);
                                }
                            },
                        ))
                        .child("Try again"),
                ),
        )
        .into_any_element()
}

fn render_transient_status_body(
    icon: Icon,
    icon_color: u32,
    title: &str,
    subtitle: &str,
    theme: &Theme,
) -> AnyElement {
    div()
        .p(px(18.))
        .rounded(px(8.))
        .bg(rgb(theme.field))
        .border_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .gap(px(12.))
        .child(icon_svg(icon, 18., icon_color))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(theme.text_ui()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child(title.to_owned()),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(subtitle.to_owned()),
                ),
        )
        .into_any_element()
}

/// Pure keystroke classifier for `PasskeyModalSession` so modal keyboard handling
/// can be verified deterministically in unit tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasskeyKeyAction {
    Cancel,
    SubmitPin,
    PinBackspace,
    PinClear,
    PinAppend(String),
    AccountPrev,
    AccountNext,
    AccountConfirm,
    Retry,
    Ignored,
}

#[must_use]
pub fn classify_passkey_key(
    phase: &CeremonyPhase,
    key: &str,
    key_char: Option<&str>,
    modifiers: Modifiers,
) -> PasskeyKeyAction {
    if key == "escape" {
        return PasskeyKeyAction::Cancel;
    }
    match phase {
        CeremonyPhase::PinRequired { .. } => {
            if key == "enter" || key == "return" {
                return PasskeyKeyAction::SubmitPin;
            }
            if key == "backspace" {
                return PasskeyKeyAction::PinBackspace;
            }
            if modifiers.control && key.eq_ignore_ascii_case("u") {
                return PasskeyKeyAction::PinClear;
            }
            if !modifiers.control && !modifiers.alt && !modifiers.platform {
                if let Some(ch) = key_char
                    && !ch.is_empty()
                    && !ch.chars().all(char::is_control)
                {
                    return PasskeyKeyAction::PinAppend(ch.to_owned());
                }
                if key.chars().count() == 1 && !key.chars().all(char::is_control) {
                    return PasskeyKeyAction::PinAppend(key.to_owned());
                }
            }
            PasskeyKeyAction::Ignored
        }
        CeremonyPhase::AccountSelection { .. } => {
            if modifiers != Modifiers::default() {
                return PasskeyKeyAction::Ignored;
            }
            match key {
                "up" => PasskeyKeyAction::AccountPrev,
                "down" => PasskeyKeyAction::AccountNext,
                "enter" | "return" => PasskeyKeyAction::AccountConfirm,
                _ => PasskeyKeyAction::Ignored,
            }
        }
        CeremonyPhase::Failed(_) => {
            if modifiers == Modifiers::default() && (key == "enter" || key == "return") {
                PasskeyKeyAction::Retry
            } else {
                PasskeyKeyAction::Ignored
            }
        }
        _ => PasskeyKeyAction::Ignored,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_webauthn::{
        BluetoothControllerStatus, HidrawNodeStatus, LinuxPasskeyEnvironment,
        PublicKeyCreationOptions, RelyingPartyEntity, UserEntity,
    };

    fn ready_diagnostics() -> LinuxPasskeyEnvironment {
        LinuxPasskeyEnvironment {
            hidraw_nodes: vec![HidrawNodeStatus {
                name: "hidraw2".into(),
                path: "/dev/hidraw2".into(),
                readable: true,
                writable: true,
                accessible: true,
                device_name: Some("YubiKey 5C NFC".into()),
                has_fido_usage_page: true,
                is_likely_fido: true,
            }],
            hidraw_total_count: 1,
            hidraw_accessible_count: 1,
            fido_hidraw_present: true,
            fido_hidraw_accessible: true,
            hidraw_permission_issue: false,
            bluetooth_controllers: vec![BluetoothControllerStatus {
                adapter_name: "hci0".into(),
                address: Some("AA:BB:CC:DD:EE:FF".into()),
            }],
            dbus_socket_present: true,
            bluetoothd_running: true,
            hybrid_bluetooth_ready: true,
            usb_remediation: None,
            bluetooth_remediation: None,
        }
    }

    #[test]
    fn masked_pin_buffer_renders_bullets_caps_at_63_bytes_and_never_leaks_in_debug() {
        let mut buf = MaskedPinBuffer::new();
        assert!(buf.is_empty());
        assert_eq!(buf.masked_bullets(), "");

        assert!(buf.push_str("942817"));
        assert_eq!(buf.char_len(), 6);
        assert_eq!(buf.masked_bullets(), "••••••");

        let dbg = format!("{buf:?}");
        let disp = format!("{buf}");
        assert!(!dbg.contains("942817"), "Debug must redact PIN: {dbg}");
        assert!(!disp.contains("942817"), "Display must redact PIN: {disp}");
        assert_eq!(dbg, "MaskedPinBuffer([REDACTED])");
        assert_eq!(disp, "[REDACTED]");

        assert!(buf.pop_char());
        assert_eq!(buf.char_len(), 5);
        assert_eq!(buf.masked_bullets(), "•••••");

        // Enforce CTAP2 63-byte UTF-8 cap.
        let long = "x".repeat(100);
        buf.push_str(&long);
        assert_eq!(buf.byte_len(), MAX_PIN_UTF8_BYTES);

        let pin = buf.take_sensitive_pin();
        assert!(buf.is_empty(), "taking SensitivePin must clear buffer");
        assert_eq!(pin.byte_len(), MAX_PIN_UTF8_BYTES);
        assert!(!format!("{pin:?}").contains("94281"));
    }

    #[test]
    fn choosing_transport_preview_produces_valid_vector_qr_metrics_and_redacted_debug() {
        let session = PasskeyModalSession::start_preview_with_diagnostics(
            "Main",
            false,
            PasskeyPreviewStage::ChoosingTransport,
            ready_diagnostics(),
        )
        .unwrap();
        assert!(session.is_private_step_active());

        let vm = session.ceremony().modal_view_model();
        assert_eq!(vm.header_title, "Sign in with passkey");
        assert_eq!(vm.rp_id, "github.com");
        assert_eq!(vm.profile_name, "Main");
        assert!(vm.can_fallback_to_chromium);

        let CeremonyPhase::ChoosingTransport {
            qr,
            usb_listening,
            hybrid_ready,
        } = vm.phase
        else {
            panic!("expected ChoosingTransport");
        };
        assert!(*usb_listening);
        assert!(*hybrid_ready);
        assert!(qr.qr_matrix.has_valid_structure());

        let metrics = compute_qr_render_metrics(&qr.qr_matrix, PASSKEY_QR_TARGET_PX);
        assert!(metrics.cell_px >= 2.0);
        assert_eq!(metrics.cell_px.fract(), 0.0, "cell_px must be integer");
        assert_eq!(
            metrics.canvas_px,
            metrics.cell_px * metrics.total_modules as f32
        );
        assert!(metrics.dark_run_count > 50);

        let raw_uri = qr.expose_fido_uri();
        assert!(raw_uri.starts_with("FIDO:/"));
        let dbg = format!("{session:?}");
        assert!(
            !dbg.contains(raw_uri),
            "Debug must NEVER leak raw FIDO:/ URI"
        );
    }

    #[test]
    fn pin_required_flow_tracks_retries_masks_input_and_resolves_ipc_command() {
        let ctx = CeremonyContext::owner_top_level("Studio", "https://nomad.watch/auth")
            .with_diagnostics(ready_diagnostics());
        let req = WebAuthnRequest::Get(PublicKeyRequestOptions {
            challenge: Base64UrlBytes::new(vec![0x11; 32]),
            timeout: Some(60_000),
            rp_id: Some("nomad.watch".into()),
            allow_credentials: Vec::new(),
            user_verification: Default::default(),
            hints: Vec::new(),
            extensions: None,
        });
        let (usb, _) = MockAuthenticatorTransport::usb_pin_challenge(
            "YubiKey 5C NFC",
            SensitivePin::new("842910"),
            3,
            4,
            Base64UrlBytes::new(b"cred-pin-1".to_vec()),
            Some(Base64UrlBytes::new(b"user-pin-1".to_vec())),
        );
        let (hybrid, _) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);

        let mut session = PasskeyModalSession::start_with_transports(
            Some("omw-pin-1".into()),
            Some(ViewId::new(7)),
            ctx,
            req,
            Some(Box::new(usb)),
            Some(Box::new(hybrid)),
        )
        .unwrap();

        let (close, cmd) = session.poll();
        assert!(!close);
        assert!(cmd.is_none());
        assert!(matches!(
            session.phase(),
            CeremonyPhase::PinRequired {
                retries_remaining: Some(3),
                ..
            }
        ));

        // Wrong PIN decrements retry counter and never leaks secret in Debug.
        assert!(session.push_pin_text("000000"));
        assert!(!format!("{session:?}").contains("000000"));
        let (close, cmd) = session.submit_pin();
        assert!(!close);
        assert!(cmd.is_none());
        assert!(session.pin_buffer().is_empty());
        assert!(matches!(
            session.phase(),
            CeremonyPhase::PinRequired {
                retries_remaining: Some(2),
                last_error: Some(_),
                ..
            }
        ));

        // Correct PIN completes and emits HostCommand::WebAuthnResolve.
        assert!(session.push_pin_text("842910"));
        let (close, cmd) = session.submit_pin();
        assert!(close);
        match cmd {
            Some(HostCommand::WebAuthnResolve {
                request_id,
                view_id,
                response_json,
            }) => {
                assert_eq!(request_id, "omw-pin-1");
                assert_eq!(view_id, 7);
                assert!(response_json.contains("\"kind\":\"assertion\""));
            }
            other => panic!("expected WebAuthnResolve, got {other:?}"),
        }
    }

    #[test]
    fn account_selection_navigates_with_arrows_and_resolves_chosen_account() {
        let ctx = CeremonyContext::owner_top_level("Main", "https://github.com/session")
            .with_diagnostics(ready_diagnostics());
        let req = WebAuthnRequest::Get(PublicKeyRequestOptions {
            challenge: Base64UrlBytes::new(vec![0x22; 32]),
            timeout: Some(60_000),
            rp_id: Some("github.com".into()),
            allow_credentials: Vec::new(),
            user_verification: Default::default(),
            hints: Vec::new(),
            extensions: None,
        });
        let accounts = vec![
            DiscoverableAccount {
                credential_id: Base64UrlBytes::new(b"cred-alice".to_vec()),
                user_id: Base64UrlBytes::new(b"uid-alice".to_vec()),
                user_name: "alice".into(),
                display_name: Some("Alice".into()),
                rp_id: "github.com".into(),
            },
            DiscoverableAccount {
                credential_id: Base64UrlBytes::new(b"cred-bob".to_vec()),
                user_id: Base64UrlBytes::new(b"uid-bob".to_vec()),
                user_name: "bob".into(),
                display_name: Some("Bob".into()),
                rp_id: "github.com".into(),
            },
        ];
        let (usb, audit) = MockAuthenticatorTransport::usb_account_chooser("YubiKey", accounts);
        let (hybrid, _) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);

        let mut session = PasskeyModalSession::start_with_transports(
            Some("omw-acct-1".into()),
            Some(ViewId::new(3)),
            ctx,
            req,
            Some(Box::new(usb)),
            Some(Box::new(hybrid)),
        )
        .unwrap();

        let (close, _) = session.poll();
        assert!(!close);
        assert!(matches!(
            session.phase(),
            CeremonyPhase::UsbTouchRequired { .. }
        ));
        let (close, _) = session.poll();
        assert!(!close);
        assert!(matches!(
            session.phase(),
            CeremonyPhase::AccountSelection { accounts } if accounts.len() == 2
        ));
        assert_eq!(session.selected_account(), 0);
        assert!(session.step_account(false));
        assert_eq!(session.selected_account(), 1);
        // Wraps around on Down and Up.
        assert!(session.step_account(false));
        assert_eq!(session.selected_account(), 0);
        assert!(session.step_account(true));
        assert_eq!(session.selected_account(), 1);

        let (close, cmd) = session.confirm_selected_account();
        assert!(close);
        assert!(matches!(
            cmd,
            Some(HostCommand::WebAuthnResolve {
                ref request_id,
                view_id: 3,
                ..
            }) if request_id == "omw-acct-1"
        ));
        assert_eq!(
            audit.lock().unwrap().selected_credential_id,
            Some(Base64UrlBytes::new(b"cred-bob".to_vec()))
        );
    }

    #[test]
    fn preview_stages_enter_every_ceremony_phase_immediately() {
        let assert_stage = |stage: PasskeyPreviewStage| {
            PasskeyModalSession::start_preview_with_diagnostics(
                "Main",
                false,
                stage,
                ready_diagnostics(),
            )
            .unwrap()
            .phase()
            .clone()
        };
        assert!(matches!(
            assert_stage(PasskeyPreviewStage::ChoosingTransport),
            CeremonyPhase::ChoosingTransport { .. }
        ));
        assert!(matches!(
            assert_stage(PasskeyPreviewStage::HybridConnecting),
            CeremonyPhase::HybridConnecting
        ));
        assert!(matches!(
            assert_stage(PasskeyPreviewStage::HybridAwaitingPhoneConfirmation),
            CeremonyPhase::HybridAwaitingPhoneConfirmation
        ));
        assert!(matches!(
            assert_stage(PasskeyPreviewStage::UsbTouchRequired),
            CeremonyPhase::UsbTouchRequired { .. }
        ));
        assert!(matches!(
            assert_stage(PasskeyPreviewStage::PinRequired),
            CeremonyPhase::PinRequired { .. }
        ));
        assert!(matches!(
            assert_stage(PasskeyPreviewStage::AccountSelection),
            CeremonyPhase::AccountSelection { accounts } if accounts.len() == 2
        ));
        assert!(matches!(
            assert_stage(PasskeyPreviewStage::Failed),
            CeremonyPhase::Failed { .. }
        ));
    }

    #[test]
    fn esc_cancel_emits_not_allowed_error_and_chromium_fallback_emits_fallback_command() {
        let make_session = |req_id: &str| {
            let ctx = CeremonyContext::owner_top_level("Main", "https://nomad.watch/register")
                .with_diagnostics(ready_diagnostics());
            let req = WebAuthnRequest::Create(PublicKeyCreationOptions {
                rp: RelyingPartyEntity {
                    id: Some("nomad.watch".into()),
                    name: "Nomad Watch".into(),
                },
                user: UserEntity {
                    id: Base64UrlBytes::new(b"u-1".to_vec()),
                    name: "owner@nomad.watch".into(),
                    display_name: "Owner".into(),
                },
                challenge: Base64UrlBytes::new(vec![0x33; 32]),
                pub_key_cred_params: vec![omasium_webauthn::PubKeyCredParam {
                    cred_type: "public-key".into(),
                    alg: -7,
                }],
                timeout: Some(60_000),
                exclude_credentials: Vec::new(),
                authenticator_selection: None,
                hints: Vec::new(),
                attestation: Default::default(),
                extensions: None,
            });
            let (usb, _) = MockAuthenticatorTransport::idle(TransportKind::UsbHid);
            let (hybrid, _) = MockAuthenticatorTransport::idle(TransportKind::HybridCable);
            PasskeyModalSession::start_with_transports(
                Some(req_id.into()),
                Some(ViewId::new(11)),
                ctx,
                req,
                Some(Box::new(usb)),
                Some(Box::new(hybrid)),
            )
            .unwrap()
        };

        // 1. Esc cancel -> NotAllowedError
        let mut s1 = make_session("omw-cancel");
        assert_eq!(
            s1.ceremony().modal_view_model().header_title,
            "Create passkey"
        );
        let cmd1 = s1.cancel_by_user();
        match cmd1 {
            Some(HostCommand::WebAuthnReject {
                request_id,
                view_id,
                dom_error_name,
                ..
            }) => {
                assert_eq!(request_id, "omw-cancel");
                assert_eq!(view_id, 11);
                assert_eq!(dom_error_name, "NotAllowedError");
            }
            other => panic!("expected WebAuthnReject(NotAllowedError), got {other:?}"),
        }
        assert_eq!(s1.phase(), &CeremonyPhase::Cancelled);
        assert!(!s1.is_private_step_active());

        // 2. Explicit "Use Chromium dialog…" click -> WebAuthnFallbackToChromium
        let mut s2 = make_session("omw-fallback");
        let cmd2 = s2.request_chromium_fallback();
        assert!(matches!(
            cmd2,
            Some(HostCommand::WebAuthnFallbackToChromium {
                ref request_id,
                view_id: 11,
            }) if request_id == "omw-fallback"
        ));
        assert_eq!(s2.phase(), &CeremonyPhase::FallbackToChromium);
        assert!(!s2.is_private_step_active());
    }

    #[test]
    fn trusted_frame_origin_rpid_policy_and_human_only_boundaries_are_enforced() {
        use omasium_broker::CallerIdentity;
        use omasium_webauthn::TrustedFrameContext;

        let req = WebAuthnRequest::Get(PublicKeyRequestOptions {
            challenge: Base64UrlBytes::new(vec![0x55; 32]),
            timeout: Some(60_000),
            rp_id: Some("github.com".into()),
            allow_credentials: Vec::new(),
            user_verification: Default::default(),
            hints: Vec::new(),
            extensions: None,
        });

        // 1. Insecure non-loopback HTTP frame URL -> SecurityError.
        let insecure_ctx = CeremonyContext::owner_top_level("Main", "http://github.com/login")
            .with_diagnostics(ready_diagnostics());
        let err = PasskeyModalSession::start_live(
            "omw-insecure".into(),
            ViewId::new(1),
            insecure_ctx,
            req.clone(),
        )
        .unwrap_err();
        assert_eq!(err.dom_exception_name(), "SecurityError");

        // 2. Spoofed rpId against trusted browser frame URL -> SecurityError.
        let spoof_ctx = CeremonyContext::owner_top_level("Main", "https://evil.example/phish")
            .with_diagnostics(ready_diagnostics());
        let err = PasskeyModalSession::start_live(
            "omw-spoof".into(),
            ViewId::new(1),
            spoof_ctx,
            req.clone(),
        )
        .unwrap_err();
        assert_eq!(err.dom_exception_name(), "SecurityError");

        // 3. Cross-origin iframe without Permissions-Policy -> NotAllowedError.
        let blocked_iframe_ctx = CeremonyContext::owner_top_level("Main", "")
            .with_frame(TrustedFrameContext::iframe(
                "https://app.example.com",
                "https://github.com/embed",
                false,
                false,
            ))
            .with_diagnostics(ready_diagnostics());
        let err = PasskeyModalSession::start_live(
            "omw-iframe-deny".into(),
            ViewId::new(1),
            blocked_iframe_ctx,
            req.clone(),
        )
        .unwrap_err();
        assert_eq!(err.dom_exception_name(), "NotAllowedError");

        // 4. Cross-origin iframe WITH explicit Permissions-Policy -> succeeds with crossOrigin=true.
        let allowed_iframe_ctx = CeremonyContext::owner_top_level("Main", "")
            .with_frame(TrustedFrameContext::iframe(
                "https://app.example.com",
                "https://github.com/embed",
                false,
                true,
            ))
            .with_diagnostics(ready_diagnostics());
        let ok_session = PasskeyModalSession::start_live(
            "omw-iframe-ok".into(),
            ViewId::new(1),
            allowed_iframe_ctx,
            req.clone(),
        )
        .unwrap();
        assert_eq!(ok_session.request_id(), Some("omw-iframe-ok"));
        assert!(ok_session.ceremony().verified_origin().origin.cross_origin);
        assert_eq!(
            ok_session
                .ceremony()
                .verified_origin()
                .origin
                .top_level_origin
                .as_deref(),
            Some("https://app.example.com")
        );

        // 5. External agent caller is unconditionally rejected (human-owner only).
        let agent_ctx = CeremonyContext::owner_top_level("Main", "https://github.com/login")
            .with_caller(CallerIdentity::ExternalClient {
                session_id: "ext-1".into(),
                client_id: "mcp-agent".into(),
            })
            .with_diagnostics(ready_diagnostics());
        let err =
            PasskeyModalSession::start_live("omw-agent".into(), ViewId::new(1), agent_ctx, req)
                .unwrap_err();
        assert!(matches!(err, WebAuthnError::HumanOnlyRequired { .. }));
        assert_eq!(err.dom_exception_name(), "NotAllowedError");
    }

    #[test]
    fn failed_phase_supports_retry_and_key_classifier_covers_all_interactive_phases() {
        let mut session = PasskeyModalSession::start_preview_with_diagnostics(
            "Main",
            false,
            PasskeyPreviewStage::Failed,
            ready_diagnostics(),
        )
        .unwrap();
        assert!(matches!(session.phase(), CeremonyPhase::Failed(_)));
        assert_eq!(
            classify_passkey_key(session.phase(), "enter", None, Modifiers::default()),
            PasskeyKeyAction::Retry
        );
        assert_eq!(
            classify_passkey_key(session.phase(), "escape", None, Modifiers::default()),
            PasskeyKeyAction::Cancel
        );

        session.retry().unwrap();
        assert!(matches!(
            session.phase(),
            CeremonyPhase::ChoosingTransport { .. }
        ));

        // Verify HybridConnecting, HybridAwaitingPhoneConfirmation, and UsbTouchRequired previews.
        let conn = PasskeyModalSession::start_preview_with_diagnostics(
            "Main",
            false,
            PasskeyPreviewStage::HybridConnecting,
            ready_diagnostics(),
        )
        .unwrap();
        assert_eq!(conn.phase(), &CeremonyPhase::HybridConnecting);

        let confirm = PasskeyModalSession::start_preview_with_diagnostics(
            "Main",
            false,
            PasskeyPreviewStage::HybridAwaitingPhoneConfirmation,
            ready_diagnostics(),
        )
        .unwrap();
        assert_eq!(
            confirm.phase(),
            &CeremonyPhase::HybridAwaitingPhoneConfirmation
        );

        let touch = PasskeyModalSession::start_preview_with_diagnostics(
            "Main",
            false,
            PasskeyPreviewStage::UsbTouchRequired,
            ready_diagnostics(),
        )
        .unwrap();
        assert!(matches!(
            touch.phase(),
            CeremonyPhase::UsbTouchRequired {
                device_name: Some(_)
            }
        ));

        // Keystroke classifier in PinRequired & AccountSelection.
        let pin_phase = CeremonyPhase::PinRequired {
            retries_remaining: Some(2),
            last_error: None,
            min_pin_length: 4,
        };
        assert_eq!(
            classify_passkey_key(&pin_phase, "7", Some("7"), Modifiers::default()),
            PasskeyKeyAction::PinAppend("7".into())
        );
        assert_eq!(
            classify_passkey_key(&pin_phase, "backspace", None, Modifiers::default()),
            PasskeyKeyAction::PinBackspace
        );
        assert_eq!(
            classify_passkey_key(&pin_phase, "enter", None, Modifiers::default()),
            PasskeyKeyAction::SubmitPin
        );

        let acct_phase = CeremonyPhase::AccountSelection { accounts: vec![] };
        assert_eq!(
            classify_passkey_key(&acct_phase, "up", None, Modifiers::default()),
            PasskeyKeyAction::AccountPrev
        );
        assert_eq!(
            classify_passkey_key(&acct_phase, "down", None, Modifiers::default()),
            PasskeyKeyAction::AccountNext
        );
        assert_eq!(
            classify_passkey_key(&acct_phase, "enter", None, Modifiers::default()),
            PasskeyKeyAction::AccountConfirm
        );
    }
}

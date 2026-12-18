//! Native Omarchy-themed GPUI Vault Autofill Picker (`OverlayKind::VaultPicker`).
//!
//! Wires `omasium-vault` directly into the trusted GPUI shell with zero built-in
//! password database:
//! - Strictly browser-process committed-origin verification via [`VaultBridge`].
//! - Unconditional refusal in Private windows and unconfirmed cross-origin iframes.
//! - Plaintext secrets NEVER render in UI text or logs; exposed solely at the moment
//!   the user confirms filling into the active CEF document (`HostCommand::FillVaultCredentials`).
//! - Read-only Linux readiness diagnostics via [`inspect_vault_setup`] when locked/unconfigured.

use gpui::{
    AnyElement, Context, FocusHandle, FontWeight, KeyDownEvent, MouseButton, Role, div, prelude::*,
    px, rgb,
};
use omasium_config::VaultConfig;
use omasium_vault::{
    AutofillContext, AutofillDecision, BackendAvailability, BackendStatus, BitwardenBackend,
    CommittedOrigin, KeePassXcBackend, MatchStrength, MatchedCredential, OnePasswordBackend,
    OriginMatcher, PassBackend, VaultBackend, VaultBackendKind, VaultBridge, VaultSetupPaths,
    inspect_vault_setup,
};

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg};

/// Evaluated state for an open GPUI Vault Autofill Picker modal.
#[derive(Clone, Debug)]
pub enum VaultPickerOutcome {
    /// Verified credentials matched against the committed browser origin.
    Ready {
        matches: Vec<MatchedCredential>,
        #[allow(dead_code)]
        clipboard_clear_secs: u64,
    },
    /// Backend is reachable, but no logins matched the committed origin.
    NoMatches,
    /// Refused because the active tab is in an ephemeral Private workspace.
    PrivateBlocked,
    /// Refused because the active tab is not an `http://` or `https://` web page.
    NotWebOrigin,
    /// Configured vault backend is `Off`, missing its CLI binary, or currently locked.
    BackendUnavailable { message: String },
    /// Refused silent autofill across a cross-origin `<iframe>` boundary.
    CrossOriginBlocked {
        top_level: String,
        iframe: String,
        reason: String,
    },
}

/// Active GPUI Vault Picker modal session owned by [`Shell`].
#[derive(Clone, Debug)]
pub struct VaultPickerSession {
    pub committed_origin: String,
    pub profile_name: String,
    #[allow(dead_code)]
    pub backend_kind: VaultBackendKind,
    pub backend_label: String,
    pub backend_status: BackendStatus,
    pub is_private: bool,
    pub selected: usize,
    pub outcome: VaultPickerOutcome,
    pub setup_recommendations: Vec<String>,
    #[allow(dead_code)]
    pub detected_clis: Vec<String>,
    pub notice: Option<String>,
}

impl VaultPickerSession {
    /// Evaluate autofill eligibility and query the configured local vault backend
    /// using strict browser-process committed-origin checks.
    #[must_use]
    pub fn evaluate_for_page(
        committed_url: &str,
        profile_name: &str,
        is_private: bool,
        config: &VaultConfig,
    ) -> Self {
        let setup = inspect_vault_setup(&VaultSetupPaths::system_default());
        let detected_clis: Vec<String> = setup
            .installed_clis
            .iter()
            .filter(|c| c.found)
            .map(|c| c.name.clone())
            .collect();
        let setup_recommendations = setup.recommendations;

        let backend_box = build_backend(config.backend);
        let (backend_label, backend_status) = match &backend_box {
            Some(backend) => (backend.name().to_owned(), backend.status()),
            None => (
                "Off (configure in config.lua)".to_owned(),
                BackendStatus {
                    kind: VaultBackendKind::Off,
                    name: "off".to_owned(),
                    availability: BackendAvailability::Disabled,
                    binary_path: None,
                    socket_path: None,
                    detail: Some(
                        "Set `vault.backend` to `1password`, `bitwarden`, `keepassxc`, `pass`, or `gopass`."
                            .to_owned(),
                    ),
                },
            ),
        };

        if is_private {
            return Self {
                committed_origin: committed_url.to_owned(),
                profile_name: profile_name.to_owned(),
                backend_kind: config.backend,
                backend_label,
                backend_status,
                is_private,
                selected: 0,
                outcome: VaultPickerOutcome::PrivateBlocked,
                setup_recommendations,
                detected_clis,
                notice: None,
            };
        }

        let origin = match CommittedOrigin::parse(committed_url) {
            Ok(o) => o,
            Err(_) => {
                return Self {
                    committed_origin: committed_url.to_owned(),
                    profile_name: profile_name.to_owned(),
                    backend_kind: config.backend,
                    backend_label,
                    backend_status,
                    is_private,
                    selected: 0,
                    outcome: VaultPickerOutcome::NotWebOrigin,
                    setup_recommendations,
                    detected_clis,
                    notice: None,
                };
            }
        };

        let origin_str = origin.as_origin_string();

        let Some(backend) = backend_box else {
            let hint = if detected_clis.is_empty() {
                "Vault bridge is disabled. Install a local vault CLI (`op`, `rbw`, `keepassxc-cli`, `pass`, or `gopass`) and enable `vault.backend` in config.lua."
                    .to_owned()
            } else {
                format!(
                    "Vault bridge is disabled in config.lua. Detected on this machine: {}.",
                    detected_clis.join(", ")
                )
            };
            return Self {
                committed_origin: origin_str,
                profile_name: profile_name.to_owned(),
                backend_kind: config.backend,
                backend_label,
                backend_status,
                is_private,
                selected: 0,
                outcome: VaultPickerOutcome::BackendUnavailable { message: hint },
                setup_recommendations,
                detected_clis,
                notice: None,
            };
        };

        match &backend_status.availability {
            BackendAvailability::Ready => {}
            BackendAvailability::Locked => {
                return Self {
                    committed_origin: origin_str,
                    profile_name: profile_name.to_owned(),
                    backend_kind: config.backend,
                    backend_label,
                    backend_status: backend_status.clone(),
                    is_private,
                    selected: 0,
                    outcome: VaultPickerOutcome::BackendUnavailable {
                        message: backend_status.detail.unwrap_or_else(|| {
                            "Vault is locked. Unlock your local password manager and retry."
                                .to_owned()
                        }),
                    },
                    setup_recommendations,
                    detected_clis,
                    notice: None,
                };
            }
            BackendAvailability::MissingBinary
            | BackendAvailability::Disabled
            | BackendAvailability::Error { .. } => {
                let message = match &backend_status.availability {
                    BackendAvailability::Error { message } => message.clone(),
                    _ => backend_status.detail.clone().unwrap_or_else(|| {
                        "Configured vault CLI is not installed or unavailable.".to_owned()
                    }),
                };
                return Self {
                    committed_origin: origin_str,
                    profile_name: profile_name.to_owned(),
                    backend_kind: config.backend,
                    backend_label,
                    backend_status,
                    is_private,
                    selected: 0,
                    outcome: VaultPickerOutcome::BackendUnavailable { message },
                    setup_recommendations,
                    detected_clis,
                    notice: None,
                };
            }
        }

        let ctx = AutofillContext::owner_top_level(profile_name, origin);
        let outcome = evaluate_with_backend(backend.as_ref(), &ctx, config);

        Self {
            committed_origin: origin_str,
            profile_name: profile_name.to_owned(),
            backend_kind: config.backend,
            backend_label,
            backend_status,
            is_private,
            selected: 0,
            outcome,
            setup_recommendations,
            detected_clis,
            notice: None,
        }
    }

    /// Number of selectable matched credentials.
    #[must_use]
    pub fn match_count(&self) -> usize {
        match &self.outcome {
            VaultPickerOutcome::Ready { matches, .. } => matches.len(),
            _ => 0,
        }
    }

    /// Move selection up or down wrapping cleanly.
    pub fn step_selection(&mut self, reverse: bool) {
        let count = self.match_count();
        if count == 0 {
            self.selected = 0;
            return;
        }
        let cur = self.selected.min(count - 1);
        self.selected = (cur + if reverse { count - 1 } else { 1 }) % count;
    }

    /// Return the currently selected matched credential, if any.
    #[must_use]
    pub fn selected_credential(&self) -> Option<&MatchedCredential> {
        match &self.outcome {
            VaultPickerOutcome::Ready { matches, .. } => matches.get(self.selected),
            _ => None,
        }
    }

    /// Fetch a live TOTP one-time code for `item_id` via the configured backend.
    pub fn fetch_totp_for_item(
        &self,
        item_id: &str,
        config: &VaultConfig,
    ) -> Result<Option<(String, u64)>, String> {
        if self.is_private {
            return Err("Vault access is disabled in Private workspaces".to_owned());
        }
        let origin = CommittedOrigin::parse(&self.committed_origin)
            .map_err(|e| format!("Invalid origin: {e}"))?;
        let Some(backend) = build_backend(config.backend) else {
            return Err("Vault backend is disabled".to_owned());
        };
        let ctx = AutofillContext::owner_top_level(&self.profile_name, origin);
        let bridge = VaultBridge::new(
            BoxedBackendRef(backend.as_ref()),
            OriginMatcher::default(),
            config,
        );
        match bridge.fetch_totp(&ctx, item_id) {
            Ok(Some(totp)) => Ok(Some((
                totp.code.expose_secret().to_owned(),
                totp.clipboard_clear.clear_after_secs,
            ))),
            Ok(None) => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }
}

/// Concise one-line readiness label for the `About` tab Vault row.
#[must_use]
pub fn vault_about_summary(config: &VaultConfig) -> String {
    match build_backend(config.backend) {
        None => {
            let setup = inspect_vault_setup(&VaultSetupPaths::system_default());
            let found: Vec<&str> = setup
                .installed_clis
                .iter()
                .filter(|c| c.found)
                .map(|c| c.name.as_str())
                .take(2)
                .collect();
            if found.is_empty() {
                "Off (zero-storage)".to_owned()
            } else {
                format!("Off · detected {}", found.join(", "))
            }
        }
        Some(backend) => {
            let status = backend.status();
            let state = match status.availability {
                BackendAvailability::Ready => "ready",
                BackendAvailability::Locked => "locked",
                BackendAvailability::MissingBinary => "CLI missing",
                BackendAvailability::Disabled => "off",
                BackendAvailability::Error { .. } => "error",
            };
            format!("{} · {state}", backend.name())
        }
    }
}

/// Helper adapter allowing `&dyn VaultBackend` to satisfy `VaultBackend` for [`VaultBridge`].
struct BoxedBackendRef<'a>(&'a dyn VaultBackend);

impl VaultBackend for BoxedBackendRef<'_> {
    fn kind(&self) -> VaultBackendKind {
        self.0.kind()
    }
    fn name(&self) -> &str {
        self.0.name()
    }
    fn status(&self) -> BackendStatus {
        self.0.status()
    }
    fn list_credentials(
        &self,
        query: &omasium_vault::VaultQuery,
    ) -> Result<Vec<omasium_vault::VaultCredential>, omasium_vault::VaultError> {
        self.0.list_credentials(query)
    }
    fn get_totp(
        &self,
        item_id: &str,
    ) -> Result<Option<omasium_vault::TotpResult>, omasium_vault::VaultError> {
        self.0.get_totp(item_id)
    }
}

fn build_backend(kind: VaultBackendKind) -> Option<Box<dyn VaultBackend>> {
    match kind {
        VaultBackendKind::Off => None,
        VaultBackendKind::OnePassword => Some(Box::new(OnePasswordBackend::new())),
        VaultBackendKind::Bitwarden => Some(Box::new(BitwardenBackend::new())),
        VaultBackendKind::KeePassXc => Some(Box::new(KeePassXcBackend::new())),
        VaultBackendKind::Pass => Some(Box::new(PassBackend::pass())),
        VaultBackendKind::Gopass => Some(Box::new(PassBackend::gopass())),
    }
}

/// Pure, deterministically testable evaluator over any [`VaultBackend`].
pub fn evaluate_with_backend(
    backend: &dyn VaultBackend,
    ctx: &AutofillContext,
    config: &VaultConfig,
) -> VaultPickerOutcome {
    let bridge = VaultBridge::new(BoxedBackendRef(backend), OriginMatcher::default(), config);
    match bridge.evaluate_autofill(ctx) {
        Ok(AutofillDecision::Ready {
            matches,
            clipboard_clear,
            ..
        }) => VaultPickerOutcome::Ready {
            matches,
            clipboard_clear_secs: clipboard_clear.clear_after_secs,
        },
        Ok(AutofillDecision::NoMatches { .. }) => VaultPickerOutcome::NoMatches,
        Ok(AutofillDecision::CrossOriginMismatchWarning {
            top_level_origin,
            iframe_origin,
            reason,
            ..
        }) => VaultPickerOutcome::CrossOriginBlocked {
            top_level: top_level_origin.as_origin_string(),
            iframe: iframe_origin.as_origin_string(),
            reason,
        },
        Err(omasium_vault::VaultError::PrivateWindowDisabled) => VaultPickerOutcome::PrivateBlocked,
        Err(err) => VaultPickerOutcome::BackendUnavailable {
            message: err.to_string(),
        },
    }
}

/// Render the native Omarchy-themed GPUI Vault Autofill Picker modal (`440 px`, Tier 2 dialog).
pub fn render_vault_picker_modal(
    session: &VaultPickerSession,
    focus_handle: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let (status_label, status_color) = match &session.backend_status.availability {
        BackendAvailability::Ready => ("Ready", theme.success),
        BackendAvailability::Locked => ("Locked", theme.warning),
        BackendAvailability::MissingBinary => ("CLI missing", theme.warning),
        BackendAvailability::Disabled => ("Disabled", theme.muted),
        BackendAvailability::Error { .. } => ("Error", theme.danger),
    };

    let body: AnyElement = match &session.outcome {
        VaultPickerOutcome::Ready { matches, .. } => {
            let selected = session.selected.min(matches.len().saturating_sub(1));
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .max_h(px(280.))
                .overflow_hidden()
                .children(matches.iter().enumerate().map(|(idx, matched)| {
                    let is_sel = idx == selected;
                    let title = matched.credential.title.clone();
                    let username = if matched.credential.username.is_empty() {
                        "(no username)".to_owned()
                    } else {
                        matched.credential.username.clone()
                    };
                    let strength_badge = match matched.match_strength {
                        MatchStrength::ExactOrigin => "Exact origin",
                        MatchStrength::ExactRegistrableDomain => "Site match",
                    };
                    let has_totp = matched.credential.has_totp;
                    let totp_item_id = matched.credential.item_id.clone();

                    div()
                        .id(("vault-cred-row", idx))
                        .role(Role::Button)
                        .cursor_pointer()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(rgb(if is_sel { theme.accent } else { theme.hairline }))
                        .bg(rgb(if is_sel { theme.selection } else { theme.field }))
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.confirm_vault_autofill_index(idx, window, cx);
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(theme.text_ui()))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(theme.foreground))
                                                .child(title),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .px(px(5.))
                                                .py(px(1.))
                                                .rounded(px(3.))
                                                .bg(rgb(theme.wash))
                                                .text_size(px(9.5))
                                                .text_color(rgb(theme.muted))
                                                .child(strength_badge),
                                        ),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(theme.font_mono.clone())
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.muted))
                                        .child(format!("{username} · ••••••••")),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .when(has_totp, |row| {
                                    row.child(
                                        div()
                                            .id(("vault-copy-totp", idx))
                                            .role(Role::Button)
                                            .cursor_pointer()
                                            .px(px(6.))
                                            .py(px(3.))
                                            .rounded(px(4.))
                                            .border_1()
                                            .border_color(rgb(theme.hairline))
                                            .hover(move |s| s.bg(rgb(hover_bg)))
                                            .text_size(px(10.))
                                            .text_color(rgb(theme.accent))
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_vault_totp(&totp_item_id, cx);
                                            }))
                                            .child("TOTP"),
                                    )
                                })
                                .child(
                                    div()
                                        .px(px(7.))
                                        .py(px(3.))
                                        .rounded(px(4.))
                                        .bg(rgb(if is_sel { theme.accent } else { theme.wash }))
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(if is_sel {
                                            theme.background
                                        } else {
                                            theme.foreground
                                        }))
                                        .child("Fill ↵"),
                                ),
                        )
                }))
                .into_any_element()
        }
        VaultPickerOutcome::NoMatches => div()
            .p(px(12.))
            .rounded(px(6.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.hairline))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .text_size(px(theme.text_ui()))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme.foreground))
                    .child("No matching logins for this origin"),
            )
            .child(
                div()
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .child(
                        "Only credentials matching the verified origin or exact eTLD+1 are shown.",
                    ),
            )
            .into_any_element(),
        VaultPickerOutcome::PrivateBlocked => div()
            .p(px(12.))
            .rounded(px(6.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.warning))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .text_size(px(theme.text_ui()))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme.warning))
                    .child("Vault autofill disabled in Private workspaces"),
            )
            .child(
                div()
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .child("Private workspaces never query local password-manager vaults."),
            )
            .into_any_element(),
        VaultPickerOutcome::NotWebOrigin => div()
            .p(px(12.))
            .rounded(px(6.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.hairline))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .text_size(px(theme.text_ui()))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme.foreground))
                    .child("Navigate to an http(s) site to autofill"),
            )
            .child(
                div()
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .child("Internal pages do not accept vault credentials."),
            )
            .into_any_element(),
        VaultPickerOutcome::CrossOriginBlocked {
            top_level,
            iframe,
            reason,
        } => div()
            .p(px(12.))
            .rounded(px(6.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.danger))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .text_size(px(theme.text_ui()))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme.danger))
                    .child("Cross-origin iframe blocked"),
            )
            .child(
                div()
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .child(format!("{reason} ({top_level} ≠ {iframe})")),
            )
            .into_any_element(),
        VaultPickerOutcome::BackendUnavailable { message } => {
            let recs = session.setup_recommendations.clone();
            div()
                .p(px(12.))
                .rounded(px(6.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(theme.text_ui()))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.foreground))
                        .child(message.clone()),
                )
                .when(!recs.is_empty(), |col| {
                    col.children(recs.into_iter().take(2).map(|rec| {
                        div()
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .child(format!("• {rec}"))
                    }))
                })
                .child(
                    div()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(10.5))
                        .text_color(rgb(theme.accent))
                        .child("Tip: run `omasium setup vault` for read-only Linux diagnostics"),
                )
                .into_any_element()
        }
    };

    div()
        .id("vault-picker-modal")
        .role(Role::Dialog)
        .aria_label("Vault Autofill")
        .track_focus(focus_handle)
        .w(px(440.))
        .max_w(px(480.))
        .p(px(16.))
        .rounded(px(8.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
        .flex()
        .flex_col()
        .gap(px(10.))
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            match event.keystroke.key.as_str() {
                "escape" => {
                    cx.stop_propagation();
                    this.close_vault_picker(window, cx);
                }
                "up" => {
                    cx.stop_propagation();
                    this.step_vault_picker_selection(true, cx);
                }
                "down" => {
                    cx.stop_propagation();
                    this.step_vault_picker_selection(false, cx);
                }
                "enter" => {
                    cx.stop_propagation();
                    this.confirm_vault_autofill_selected(window, cx);
                }
                _ => {}
            }
        }))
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
                        .child(icon_svg(Icon::Key, 15., theme.accent))
                        .child(
                            div()
                                .text_size(px(theme.text_title()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child("Vault Autofill"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .bg(rgb(theme.wash))
                                .text_size(px(10.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(status_color))
                                .child(format!("{} · {status_label}", session.backend_label)),
                        )
                        .child(
                            div()
                                .id("vault-picker-close")
                                .role(Role::Button)
                                .aria_label("Close Vault picker")
                                .cursor_pointer()
                                .w(px(22.))
                                .h(px(22.))
                                .rounded(px(4.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_vault_picker(window, cx);
                                }))
                                .child(icon_svg(Icon::Close, 13., theme.muted)),
                        ),
                ),
        )
        .child(
            div()
                .px(px(8.))
                .py(px(5.))
                .rounded(px(5.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .child(icon_svg(Icon::Lock, 12., theme.accent))
                        .child(
                            div()
                                .truncate()
                                .font_family(theme.font_mono.clone())
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.foreground))
                                .child(session.committed_origin.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(10.))
                        .text_color(rgb(theme.muted))
                        .child(format!("Profile: {}", session.profile_name)),
                ),
        )
        .child(body)
        .when_some(session.notice.clone(), |col, notice| {
            col.child(
                div()
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .bg(rgb(theme.wash))
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.accent))
                    .child(notice),
            )
        })
        .child(
            div()
                .pt(px(4.))
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(10.5))
                .text_color(rgb(theme.muted))
                .child("Zero local password storage · verified origin only")
                .child("↑ ↓ Select · ↵ Fill · Esc Close"),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_vault::{MockVaultBackend, SecretString, VaultCredential};

    #[test]
    fn vault_picker_matches_exact_origin_and_blocks_mismatched_sites() {
        let mock = MockVaultBackend::new()
            .with_credential(VaultCredential {
                item_id: "1".into(),
                title: "GitHub Personal".into(),
                username: "octocat".into(),
                password: SecretString::new("super-secret"),
                origins: vec!["https://github.com/login".into()],
                has_totp: true,
                vault_name: Some("Personal".into()),
            })
            .with_credential(VaultCredential {
                item_id: "2".into(),
                title: "Other Site".into(),
                username: "other".into(),
                password: SecretString::new("nope"),
                origins: vec!["https://example.org".into()],
                has_totp: false,
                vault_name: None,
            });
        let origin = CommittedOrigin::parse("https://github.com/session").unwrap();
        let ctx = AutofillContext::owner_top_level("Main", origin);
        let outcome = evaluate_with_backend(&mock, &ctx, &VaultConfig::default());
        match outcome {
            VaultPickerOutcome::Ready { matches, .. } => {
                assert_eq!(matches.len(), 1);
                assert_eq!(matches[0].credential.username, "octocat");
                assert_eq!(matches[0].match_strength, MatchStrength::ExactOrigin);
            }
            other => panic!("expected Ready outcome, got {other:?}"),
        }
    }

    #[test]
    fn vault_picker_refuses_private_windows_and_cross_origin_iframes() {
        let mock = MockVaultBackend::new();
        let top = CommittedOrigin::parse("https://bank.example").unwrap();
        let iframe = CommittedOrigin::parse("https://evil.example").unwrap();

        let priv_ctx =
            AutofillContext::owner_top_level("Main", top.clone()).with_private(true, false);
        assert!(matches!(
            evaluate_with_backend(&mock, &priv_ctx, &VaultConfig::default()),
            VaultPickerOutcome::PrivateBlocked
        ));

        let xorigin_ctx = AutofillContext::owner_top_level("Main", top).with_iframe(iframe);
        assert!(matches!(
            evaluate_with_backend(&mock, &xorigin_ctx, &VaultConfig::default()),
            VaultPickerOutcome::CrossOriginBlocked { .. }
        ));
    }

    #[test]
    fn vault_picker_rejects_internal_non_web_pages() {
        let session = VaultPickerSession::evaluate_for_page(
            "omasium://journal/",
            "Main",
            false,
            &VaultConfig::default(),
        );
        assert!(matches!(session.outcome, VaultPickerOutcome::NotWebOrigin));
    }
}

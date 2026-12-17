//! Owner-only `VaultBridge` coordinator enforcing Private-window boundaries,
//! strict exact-origin / eTLD+1 filtering, cross-origin iframe refusal, and TOTP
//! clipboard auto-clear metadata (`BWB-1676`, `docs/auth-extensions.md` §3 & §4.3).

use crate::backend::{ClipboardAutoClear, TotpResult, VaultBackend, VaultCredential, VaultQuery};
use crate::error::VaultError;
use crate::origin::{CommittedOrigin, FrameOriginCheck, MatchStrength, OriginMatcher};
use omasium_broker::CallerIdentity;
use omasium_config::VaultConfig;

/// Enforce that vault access belongs strictly to the human owner.
///
/// External agent clients, `OrganizeGrant` sessions, and tab `Loan` callers are
/// unconditionally rejected (`docs/auth-extensions.md` §4.3).
pub fn require_vault_owner_access(caller: &CallerIdentity) -> Result<(), VaultError> {
    match caller {
        CallerIdentity::Owner { .. } => Ok(()),
        other => Err(VaultError::OwnerOnlyDenied {
            caller_kind: other.summary().kind,
        }),
    }
}

/// Trusted browser-supplied context for an autofill or TOTP request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutofillContext {
    pub caller: CallerIdentity,
    pub profile_name: String,
    pub is_private: bool,
    /// Must be explicitly enabled per-profile/config for Private windows (default `false`).
    pub allow_in_private: bool,
    /// Committed top-level tab origin from trusted browser state.
    pub top_level_origin: CommittedOrigin,
    /// Committed origin of the focused `<iframe>`, if the focused login input is inside one.
    pub focused_frame_origin: Option<CommittedOrigin>,
    /// Explicit human confirmation after viewing a [`AutofillDecision::CrossOriginMismatchWarning`].
    /// MUST be `false` for silent/initial autofill triggers.
    pub cross_origin_iframe_confirmed: bool,
}

impl AutofillContext {
    /// Construct a standard non-private human-owner top-level autofill context.
    #[must_use]
    pub fn owner_top_level(
        profile_name: impl Into<String>,
        top_level_origin: CommittedOrigin,
    ) -> Self {
        Self {
            caller: CallerIdentity::Owner {
                pairing_id: "local-owner".to_owned(),
                label: "human-owner".to_owned(),
            },
            profile_name: profile_name.into(),
            is_private: false,
            allow_in_private: false,
            top_level_origin,
            focused_frame_origin: None,
            cross_origin_iframe_confirmed: false,
        }
    }

    /// Attach a focused `<iframe>` committed origin.
    #[must_use]
    pub fn with_iframe(mut self, iframe_origin: CommittedOrigin) -> Self {
        self.focused_frame_origin = Some(iframe_origin);
        self
    }

    /// Mark the context as originating from a Private window.
    #[must_use]
    pub fn with_private(mut self, is_private: bool, allow_in_private: bool) -> Self {
        self.is_private = is_private;
        self.allow_in_private = allow_in_private;
        self
    }

    /// Override the caller identity (for authority testing / broker wiring).
    #[must_use]
    pub fn with_caller(mut self, caller: CallerIdentity) -> Self {
        self.caller = caller;
        self
    }

    /// Record explicit human confirmation after reviewing a cross-origin iframe warning.
    #[must_use]
    pub fn with_cross_origin_confirmed(mut self, confirmed: bool) -> Self {
        self.cross_origin_iframe_confirmed = confirmed;
        self
    }
}

/// Credential matched against the verified committed origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedCredential {
    pub credential: VaultCredential,
    pub match_strength: MatchStrength,
}

/// Decision returned to the trusted GPUI Vault Picker (`docs/auth-extensions.md` §3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutofillDecision {
    /// Exact-origin / exact-eTLD+1 credentials ready for display in the trusted GPUI picker.
    Ready {
        committed_origin: CommittedOrigin,
        profile_name: String,
        matches: Vec<MatchedCredential>,
        clipboard_clear: ClipboardAutoClear,
    },
    /// No vault credentials matched the committed origin.
    NoMatches {
        committed_origin: CommittedOrigin,
        profile_name: String,
    },
    /// Focused form lives in a cross-origin `<iframe>`: silent autofill refused!
    CrossOriginMismatchWarning {
        top_level_origin: CommittedOrigin,
        iframe_origin: CommittedOrigin,
        same_registrable_domain: bool,
        reason: String,
        requires_explicit_confirmation: bool,
    },
}

/// High-level vault coordinator binding a [`VaultBackend`], [`OriginMatcher`],
/// and [`ClipboardAutoClear`] policy.
pub struct VaultBridge<B: VaultBackend> {
    backend: B,
    matcher: OriginMatcher,
    clipboard_clear: ClipboardAutoClear,
}

impl<B: VaultBackend> VaultBridge<B> {
    #[must_use]
    pub fn new(backend: B, matcher: OriginMatcher, config: &VaultConfig) -> Self {
        Self {
            backend,
            matcher,
            clipboard_clear: ClipboardAutoClear {
                clear_after_secs: config.clear_clipboard_secs,
                trigger: config.trigger.clone(),
            },
        }
    }

    #[must_use]
    pub fn with_defaults(backend: B) -> Self {
        Self::new(backend, OriginMatcher::default(), &VaultConfig::default())
    }

    #[must_use]
    pub fn backend(&self) -> &B {
        &self.backend
    }

    #[must_use]
    pub const fn matcher(&self) -> &OriginMatcher {
        &self.matcher
    }

    #[must_use]
    pub const fn clipboard_clear(&self) -> &ClipboardAutoClear {
        &self.clipboard_clear
    }

    /// Evaluate an autofill request strictly against owner authority, Private-window policy,
    /// cross-origin iframe refusal, and exact eTLD+1 / committed origin credential matching.
    pub fn evaluate_autofill(&self, ctx: &AutofillContext) -> Result<AutofillDecision, VaultError> {
        require_vault_owner_access(&ctx.caller)?;
        if ctx.is_private && !ctx.allow_in_private {
            return Err(VaultError::PrivateWindowDisabled);
        }

        let effective_origin = match self
            .matcher
            .evaluate_frame(&ctx.top_level_origin, ctx.focused_frame_origin.as_ref())
        {
            FrameOriginCheck::TopLevel { origin } | FrameOriginCheck::SameOrigin { origin } => {
                origin
            }
            FrameOriginCheck::CrossOriginMismatch {
                top_level_origin,
                iframe_origin,
                same_registrable_domain,
                reason,
            } => {
                if !ctx.cross_origin_iframe_confirmed {
                    return Ok(AutofillDecision::CrossOriginMismatchWarning {
                        top_level_origin,
                        iframe_origin,
                        same_registrable_domain,
                        reason,
                        requires_explicit_confirmation: true,
                    });
                }
                // Even after explicit human confirmation, ONLY match credentials belonging
                // to the iframe's own committed origin — never the parent page's credentials!
                iframe_origin
            }
        };

        let query = VaultQuery::new(effective_origin.clone(), ctx.profile_name.clone());
        let raw_candidates = self.backend.list_credentials(&query)?;

        let mut matched = Vec::new();
        for cred in raw_candidates {
            let best_strength = cred
                .origins
                .iter()
                .filter_map(|origin_str| {
                    self.matcher
                        .match_candidate_url(&effective_origin, origin_str)
                })
                .min(); // `MatchStrength::ExactOrigin < MatchStrength::ExactRegistrableDomain`
            if let Some(match_strength) = best_strength {
                matched.push(MatchedCredential {
                    credential: cred,
                    match_strength,
                });
            }
        }

        // Rank ExactOrigin matches ahead of ExactRegistrableDomain matches deterministically.
        matched.sort_by(|a, b| {
            a.match_strength
                .cmp(&b.match_strength)
                .then_with(|| a.credential.title.cmp(&b.credential.title))
                .then_with(|| a.credential.username.cmp(&b.credential.username))
        });

        if matched.is_empty() {
            Ok(AutofillDecision::NoMatches {
                committed_origin: effective_origin,
                profile_name: ctx.profile_name.clone(),
            })
        } else {
            Ok(AutofillDecision::Ready {
                committed_origin: effective_origin,
                profile_name: ctx.profile_name.clone(),
                matches: matched,
                clipboard_clear: self.clipboard_clear.clone(),
            })
        }
    }

    /// Retrieve a live TOTP one-time code for `item_id` with configured clipboard auto-clear metadata.
    ///
    /// Refuses non-owner callers, disabled Private windows, and unconfirmed cross-origin iframes.
    pub fn fetch_totp(
        &self,
        ctx: &AutofillContext,
        item_id: &str,
    ) -> Result<Option<TotpResult>, VaultError> {
        require_vault_owner_access(&ctx.caller)?;
        if ctx.is_private && !ctx.allow_in_private {
            return Err(VaultError::PrivateWindowDisabled);
        }
        if let FrameOriginCheck::CrossOriginMismatch { reason, .. } = self
            .matcher
            .evaluate_frame(&ctx.top_level_origin, ctx.focused_frame_origin.as_ref())
            && !ctx.cross_origin_iframe_confirmed
        {
            return Err(VaultError::InvalidOrigin {
                raw: ctx
                    .focused_frame_origin
                    .as_ref()
                    .map_or_else(String::new, CommittedOrigin::as_origin_string),
                reason,
            });
        }

        let mut totp = self.backend.get_totp(item_id)?;
        if let Some(result) = &mut totp {
            result.clipboard_clear = self.clipboard_clear.clone();
        }
        Ok(totp)
    }
}

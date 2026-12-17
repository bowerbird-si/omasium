//! Deterministic note keys (`Page` by cleaned canonical URL or `PinId`, and
//! `Workspace` by `ws-<slug>.md`) and canonical URL cleaning (`docs/right-panel.md` §3).

use crate::error::NotesError;
use omasium_core::PinId;
use omasium_extract::url_hygiene::{has_dangerous_scheme, strip_tracking_query_params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

/// Additional common marketing/referral tracking parameters stripped on top of
/// `omasium-extract`'s hygiene list so UTM/SPA/campaign noise never orphans a note.
const EXTRA_TRACKING_PARAMS: &[&str] = &[
    "_ga",
    "_gl",
    "ck_subscriber_id",
    "fb_action_ids",
    "fb_action_types",
    "fb_source",
    "li_fat_id",
    "oly_anon_id",
    "oly_enc_id",
    "ref",
    "s_cid",
    "scid",
    "ttclid",
    "twclid",
];

fn is_extra_tracking_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("hsa_")
        || lower.starts_with("mtm_")
        || lower.starts_with("pk_")
        || lower.starts_with("wt.")
        || EXTRA_TRACKING_PARAMS.contains(&lower.as_str())
}

/// High-level scope of an owner-only note (`docs/right-panel.md` §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteScope {
    Page,
    Workspace,
}

/// Deterministic binding key for an owner-only Markdown note.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoteKey {
    /// Page note keyed deterministically by cleaned canonical URL.
    PageUrl { canonical_url: String },
    /// Page note bound to a persistent [`PinId`] so drifting away from the
    /// pin's home URL keeps the pin's note attached.
    Pin { pin_id: PinId },
    /// Workspace scratchpad keyed by slug (`ws-<slug>.md`).
    Workspace { slug: String },
}

impl NoteKey {
    /// Construct a Page note key from a raw URL after canonicalization.
    pub fn for_page_url(raw_url: &str) -> Result<Self, NotesError> {
        let canonical_url = canonicalize_note_url(raw_url)?;
        Ok(Self::PageUrl { canonical_url })
    }

    /// Construct a Pin-bound Page note key.
    #[must_use]
    pub const fn for_pin(pin_id: PinId) -> Self {
        Self::Pin { pin_id }
    }

    /// Resolve a Page note key following `docs/right-panel.md` §3:
    /// if the tab belongs to a Pin or Pinned Folder item, bind to `pin_id`;
    /// otherwise bind to the cleaned canonical URL.
    pub fn for_page_or_pin(raw_url: &str, pin_id: Option<PinId>) -> Result<Self, NotesError> {
        if let Some(pin_id) = pin_id {
            Ok(Self::Pin { pin_id })
        } else {
            Self::for_page_url(raw_url)
        }
    }

    /// Construct a Workspace note key from a workspace name or slug (`ws-<slug>.md`).
    pub fn for_workspace(workspace_name: &str) -> Result<Self, NotesError> {
        let slug = slugify_workspace(workspace_name)?;
        Ok(Self::Workspace { slug })
    }

    /// Return the high-level scope (`Page` or `Workspace`).
    #[must_use]
    pub const fn scope(&self) -> NoteScope {
        match self {
            Self::PageUrl { .. } | Self::Pin { .. } => NoteScope::Page,
            Self::Workspace { .. } => NoteScope::Workspace,
        }
    }

    /// Return the deterministic `.md` filename inside `notes.dir`.
    ///
    /// - Workspace: `ws-<slug>.md`
    /// - Pin: `pin-<ulid>.md`
    /// - Page URL: `page-<host-slug>-<sha256-16>.md`
    #[must_use]
    pub fn file_name(&self) -> String {
        match self {
            Self::Workspace { slug } => format!("ws-{slug}.md"),
            Self::Pin { pin_id } => format!("pin-{}.md", pin_id.as_ulid()),
            Self::PageUrl { canonical_url } => {
                let host_slug = extract_host_slug(canonical_url);
                let digest = Sha256::digest(canonical_url.as_bytes());
                let short_hash = &hex::encode(digest)[..16];
                format!("page-{host_slug}-{short_hash}.md")
            }
        }
    }
}

/// Clean and canonicalize a page URL for deterministic note keying and citation.
///
/// - Rejects dangerous schemes (`javascript:`, `data:`, `file:`, `blob:`, `vbscript:`)
///   and non-`http`/`https` schemes.
/// - Strips embedded credentials (userinfo), fragments (`#...`), and tracking
///   query parameters (`utm_*`, `fbclid`, `gclid`, `mc_*`, etc.).
/// - Normalizes scheme/host casing, strips trailing FQDN dot, normalizes non-root
///   trailing slashes, and sorts remaining query parameters deterministically.
pub fn canonicalize_note_url(raw_url: &str) -> Result<String, NotesError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(NotesError::InvalidUrl {
            url: raw_url.to_owned(),
            reason: "URL cannot be empty".to_owned(),
        });
    }
    if has_dangerous_scheme(trimmed) {
        return Err(NotesError::BlockedUrlScheme {
            url: trimmed.to_owned(),
        });
    }

    let mut parsed = Url::parse(trimmed).map_err(|err| NotesError::InvalidUrl {
        url: trimmed.to_owned(),
        reason: err.to_string(),
    })?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(NotesError::BlockedUrlScheme {
            url: trimmed.to_owned(),
        });
    }
    if parsed.host_str().is_none() {
        return Err(NotesError::InvalidUrl {
            url: trimmed.to_owned(),
            reason: "URL must include a host".to_owned(),
        });
    }

    // Never leak embedded credentials into note keys or filenames.
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);

    // Strip trailing FQDN dot (e.g. `example.com.` -> `example.com`).
    if let Some(host) = parsed.host_str().map(str::to_owned) {
        let stripped = host.trim_end_matches('.');
        if !stripped.is_empty() && stripped != host {
            let _ = parsed.set_host(Some(stripped));
        }
    }

    // Strip fragments so SPA hash / section anchors never orphan a note.
    parsed.set_fragment(None);

    // Reuse `omasium-extract` tracking hygiene, then drop extra tracking params
    // and sort remaining query parameters deterministically.
    strip_tracking_query_params(&mut parsed);
    if parsed.query().is_some() {
        let mut kept: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| !is_extra_tracking_param(k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept.is_empty() {
            parsed.set_query(None);
        } else {
            kept.sort();
            let mut serializer = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in kept {
                serializer.append_pair(&k, &v);
            }
            let encoded = serializer.finish();
            parsed.set_query(Some(&encoded));
        }
    }

    // Normalize non-root trailing slashes (`/docs/intro/` -> `/docs/intro`).
    let path = parsed.path().to_owned();
    if path.len() > 1 && path.ends_with('/') {
        let trimmed_path = path.trim_end_matches('/');
        if trimmed_path.is_empty() {
            parsed.set_path("/");
        } else {
            parsed.set_path(trimmed_path);
        }
    }

    Ok(parsed.to_string())
}

/// Convert a workspace name into a filesystem-safe lowercase ASCII slug for `ws-<slug>.md`.
///
/// Rejects path traversal inputs (`..`, `/`, `\`) and control characters outright.
pub fn slugify_workspace(raw: &str) -> Result<String, NotesError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(NotesError::InvalidWorkspaceSlug {
            raw: raw.to_owned(),
        });
    }

    let mut slug = String::with_capacity(trimmed.len());
    let mut prev_dash = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }

    if slug.is_empty() || slug.len() > 64 {
        return Err(NotesError::InvalidWorkspaceSlug {
            raw: raw.to_owned(),
        });
    }
    Ok(slug)
}

fn extract_host_slug(canonical_url: &str) -> String {
    let host = Url::parse(canonical_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "page".to_owned());

    let mut out = String::with_capacity(host.len().min(48));
    let mut prev_dash = false;
    for ch in host.chars() {
        if out.len() >= 48 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "page".to_owned()
    } else {
        out
    }
}

//! Opt-in Omarchy Desktop Launcher Tab Index (`BWB-1541`).
//!
//! Exports ONLY eligible human tab titles, safe cleaned origins (`scheme://host[:port]`),
//! optional workspace IDs, and stable focus IDs for desktop launcher integration.
//!
//! Strictly excludes:
//! - Private windows and Private tabs
//! - Tabs with active content loans (`active_loans`)
//! - External agent / CLI-controlled tabs and active private hand-off challenges
//! - Non-eligible schemes (`data:`, `blob:`, `javascript:`, `file:`, `about:`)
//! - OAuth/SSO callback handshakes
//! - All query strings, URL fragments, paths, and embedded credentials

use omasium_core::{BrowserState, ProfileKind, TabId, WindowId, WorkspaceId};
use omasium_routing::detect_oauth_handshake;
use serde::{Deserialize, Serialize};
use url::Url;

/// Schema version for the exported launcher index JSON payload.
pub const LAUNCHER_INDEX_VERSION: u32 = 1;

/// Configuration controlling opt-in Omarchy launcher publishing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherIndexConfig {
    /// Launcher export is strictly opt-in (`false` by default).
    pub enabled: bool,
    /// Include the optional browser workspace name on exported rows.
    pub include_workspace_name: bool,
    /// Maximum UTF-8 character length for exported tab titles.
    pub max_title_len: usize,
}

impl Default for LauncherIndexConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            include_workspace_name: true,
            max_title_len: 140,
        }
    }
}

/// Lightweight tab metadata snapshot fed into [`LauncherIndexBuilder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LauncherTabInput {
    pub tab_id: TabId,
    pub window_id: WindowId,
    pub title: String,
    pub url: String,
    pub profile_name: String,
    pub workspace_id: Option<WorkspaceId>,
    pub workspace_name: Option<String>,
    pub is_private: bool,
    pub is_private_window: bool,
    pub has_active_loan: bool,
    pub is_agent_tab: bool,
    pub in_private_handoff: bool,
    pub is_pinned: bool,
}

/// Single launcher-visible entry representing one eligible human browser tab.
///
/// Carries strictly a cleaned title, a safe origin (`scheme://host[:port]` with
/// zero query strings, fragments, paths, or userinfo), optional workspace context,
/// and a stable focus ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherIndexEntry {
    /// Stable opaque focus identifier selected by the desktop launcher (e.g. `omasium:tab:<id>`).
    pub focus_id: String,
    pub tab_id: TabId,
    pub window_id: WindowId,
    pub title: String,
    /// Cleaned `scheme://host[:port]` origin (never contains query strings, fragments, or userinfo).
    pub origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_name: Option<String>,
    pub profile_name: String,
    pub is_pinned: bool,
}

/// Complete serializable snapshot published to the Omarchy desktop launcher.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherIndexSnapshot {
    pub version: u32,
    pub enabled: bool,
    pub entries: Vec<LauncherIndexEntry>,
}

impl LauncherIndexSnapshot {
    /// Look up an exported entry by its stable `focus_id`.
    #[must_use]
    pub fn find_by_focus_id(&self, focus_id: &str) -> Option<&LauncherIndexEntry> {
        self.entries.iter().find(|entry| entry.focus_id == focus_id)
    }

    /// Serialize this snapshot as compact JSON for local launcher consumption.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// Builds privacy-filtered [`LauncherIndexSnapshot`]s from live browser state or tab snapshots.
#[derive(Clone, Debug, Default)]
pub struct LauncherIndexBuilder {
    config: LauncherIndexConfig,
}

impl LauncherIndexBuilder {
    /// Create a new builder with the provided opt-in configuration.
    #[must_use]
    pub const fn new(config: LauncherIndexConfig) -> Self {
        Self { config }
    }

    /// Create an enabled builder with default hygiene limits.
    #[must_use]
    pub fn enabled() -> Self {
        Self::new(LauncherIndexConfig {
            enabled: true,
            ..LauncherIndexConfig::default()
        })
    }

    /// Borrow the builder configuration.
    #[must_use]
    pub const fn config(&self) -> &LauncherIndexConfig {
        &self.config
    }

    /// Build a launcher snapshot directly from [`BrowserState`].
    #[must_use]
    pub fn build_from_browser_state(&self, state: &BrowserState) -> LauncherIndexSnapshot {
        if !self.config.enabled {
            return LauncherIndexSnapshot {
                version: LAUNCHER_INDEX_VERSION,
                enabled: false,
                entries: Vec::new(),
            };
        }

        let mut inputs = Vec::new();
        for win in state.windows() {
            let is_private_window = win.is_private();
            let workspace_name = win
                .workspace_id
                .and_then(|id| state.workspace(id))
                .map(|ws| ws.name.clone());
            for &tab_id in &win.tabs {
                let Some(tab) = state.tab(tab_id) else {
                    continue;
                };
                let profile = state.profile(tab.profile_id);
                let is_private_profile = profile.is_some_and(|p| p.kind == ProfileKind::Private);
                let profile_name = profile
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| "Main".to_owned());
                inputs.push(LauncherTabInput {
                    tab_id: tab.id,
                    window_id: win.id,
                    title: tab.title.clone(),
                    url: tab.current_url.clone(),
                    profile_name,
                    workspace_id: win.workspace_id,
                    workspace_name: workspace_name.clone(),
                    is_private: tab.is_private || is_private_profile,
                    is_private_window,
                    has_active_loan: !tab.lifecycle.active_loans.is_empty(),
                    is_agent_tab: !tab.lifecycle.active_grants.is_empty(),
                    in_private_handoff: false,
                    is_pinned: tab.is_pinned(),
                });
            }
        }
        self.build_from_inputs(&inputs)
    }

    /// Build a launcher snapshot from an explicit slice of [`LauncherTabInput`] records.
    #[must_use]
    pub fn build_from_inputs(&self, inputs: &[LauncherTabInput]) -> LauncherIndexSnapshot {
        if !self.config.enabled {
            return LauncherIndexSnapshot {
                version: LAUNCHER_INDEX_VERSION,
                enabled: false,
                entries: Vec::new(),
            };
        }

        let mut entries = Vec::new();
        for item in inputs {
            if let Some(entry) = self.convert_entry(item) {
                entries.push(entry);
            }
        }

        LauncherIndexSnapshot {
            version: LAUNCHER_INDEX_VERSION,
            enabled: true,
            entries,
        }
    }

    fn convert_entry(&self, item: &LauncherTabInput) -> Option<LauncherIndexEntry> {
        if item.is_private
            || item.is_private_window
            || item.has_active_loan
            || item.is_agent_tab
            || item.in_private_handoff
        {
            return None;
        }
        if item.profile_name.eq_ignore_ascii_case("private") {
            return None;
        }
        // Exclude OAuth/SSO callback & authorization handshake tabs completely.
        if detect_oauth_handshake(&item.url).is_some() {
            return None;
        }

        let origin = clean_safe_origin(&item.url)?;
        let title = clean_tab_title(&item.title, &origin, self.config.max_title_len);
        let focus_id = stable_tab_focus_id(item.tab_id);

        Some(LauncherIndexEntry {
            focus_id,
            tab_id: item.tab_id,
            window_id: item.window_id,
            title,
            origin,
            workspace_id: item.workspace_id,
            workspace_name: if self.config.include_workspace_name {
                item.workspace_name.clone()
            } else {
                None
            },
            profile_name: item.profile_name.clone(),
            is_pinned: item.is_pinned,
        })
    }
}

/// Produce the canonical stable focus ID for a browser tab.
#[must_use]
pub fn stable_tab_focus_id(tab_id: TabId) -> String {
    format!("omasium:tab:{tab_id}")
}

/// Extract a strictly cleaned safe origin (`scheme://host[:port]`) from a raw tab URL.
///
/// - Accepts only `http` and `https` URLs with a valid host.
/// - Strips ALL userinfo (`user:pass@`), paths, query strings (`?...`), and fragments (`#...`).
/// - Rejects `data:`, `blob:`, `javascript:`, `file:`, `about:`, and malformed URLs.
#[must_use]
pub fn clean_safe_origin(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    if host.is_empty() {
        return None;
    }
    match parsed.port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

/// Clean a human tab title for launcher export, preventing raw URL titles from leaking
/// query strings, fragments, or embedded credentials.
#[must_use]
pub fn clean_tab_title(raw_title: &str, safe_origin: &str, max_chars: usize) -> String {
    let collapsed: String = raw_title
        .split_whitespace()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    let candidate = if collapsed.is_empty() {
        safe_origin.to_owned()
    } else if looks_like_url_with_sensitive_tail(&collapsed) {
        clean_safe_origin(&collapsed).unwrap_or_else(|| safe_origin.to_owned())
    } else {
        collapsed
    };

    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (idx, ch) in candidate.chars().enumerate() {
        if idx >= max_chars {
            break;
        }
        if !ch.is_control() {
            out.push(ch);
        }
    }
    if out.is_empty() {
        safe_origin.to_owned()
    } else {
        out
    }
}

fn looks_like_url_with_sensitive_tail(text: &str) -> bool {
    if !(text.starts_with("http://") || text.starts_with("https://")) {
        return false;
    }
    text.contains('?') || text.contains('#') || text.contains('@')
}

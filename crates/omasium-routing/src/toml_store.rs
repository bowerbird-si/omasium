//! Persistent `~/.config/omasium/routing.toml` store supporting 1-click
//! "Always open this site in…" add/remove below `config.lua` precedence
//! (`docs/routing-peek.md` §4, `BWB-1682`).

use crate::error::RoutingError;
use crate::hygiene::run_stage1_hygiene;
use omasium_config::{ExternalLinkFocus, OmasiumConfig, RoutingRuleConfig};
use omasium_core::UlidGenerator;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Current `routing.toml` file format version.
pub const ROUTING_TOML_VERSION: u32 = 1;

/// Single persisted site routing rule inside `~/.config/omasium/routing.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRoutingRule {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    pub workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<ExternalLinkFocus>,
}

impl StoredRoutingRule {
    /// Convert this persisted TOML rule into a [`RoutingRuleConfig`].
    #[must_use]
    pub fn to_config_rule(&self) -> RoutingRuleConfig {
        RoutingRuleConfig {
            host: self.host.clone(),
            path: self.path.clone(),
            source_app: self.source_app.clone(),
            scheme: self.scheme.clone(),
            workspace: self.workspace.clone(),
            profile: self.profile.clone(),
            focus: self.focus,
        }
    }

    fn same_matcher(&self, other: &RoutingRuleConfig) -> bool {
        opt_eq_ci(self.host.as_deref(), other.host.as_deref())
            && self.path.as_deref().map(str::trim) == other.path.as_deref().map(str::trim)
            && opt_eq_ci(self.source_app.as_deref(), other.source_app.as_deref())
            && opt_eq_ci(self.scheme.as_deref(), other.scheme.as_deref())
    }
}

fn opt_eq_ci(a: Option<&str>, b: Option<&str>) -> bool {
    match (a.map(str::trim), b.map(str::trim)) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RoutingTomlFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    rules: Vec<StoredRoutingRule>,
}

const fn default_version() -> u32 {
    ROUTING_TOML_VERSION
}

/// Scope selector for 1-click "Always open this site in…" rule creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SiteRuleScope {
    /// Bind the full host (e.g. `host = "github.com"`).
    HostOnly,
    /// Bind host + leading N path segments as a wildcard glob
    /// (e.g. `segments = 1` on `https://github.com/ginger/api/pull/42` ->
    /// `host = "github.com"`, `path = "/ginger/*"`).
    HostAndPathPrefix { segments: usize },
}

/// Action plan returned for 1-click UI rule creation (`docs/routing-peek.md` §4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OneClickRulePlan {
    /// Persist directly into `~/.config/omasium/routing.toml`.
    SaveToRoutingToml { rule: RoutingRuleConfig },
    /// `config.lua` already defines `routing.rules`; surface a 1-click copyable
    /// Lua snippet instead of silently clobbering user Lua.
    CopyLuaSnippet {
        rule: RoutingRuleConfig,
        lua_snippet: String,
        reason: String,
    },
}

/// Build a [`RoutingRuleConfig`] from a live page URL for 1-click "Always open this site in…".
pub fn build_site_rule_for_url(
    raw_url: &str,
    scope: SiteRuleScope,
    workspace: impl Into<String>,
    profile: Option<String>,
    focus: Option<ExternalLinkFocus>,
) -> Result<RoutingRuleConfig, RoutingError> {
    let hygiene = run_stage1_hygiene(raw_url)?;
    let host = hygiene.host.ok_or_else(|| RoutingError::InvalidRule {
        reason: format!("URL `{raw_url}` does not have a host to bind a site rule"),
    })?;

    let path = match scope {
        SiteRuleScope::HostOnly => None,
        SiteRuleScope::HostAndPathPrefix { segments } => {
            if segments == 0 {
                None
            } else {
                let parts: Vec<&str> = hygiene
                    .path
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .take(segments)
                    .collect();
                if parts.is_empty() {
                    None
                } else {
                    Some(format!("/{}/*", parts.join("/")))
                }
            }
        }
    };

    let rule = RoutingRuleConfig {
        host: Some(host),
        path,
        source_app: None,
        scheme: None,
        workspace: workspace.into().trim().to_owned(),
        profile: profile
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty()),
        focus,
    };
    validate_rule(&rule)?;
    Ok(rule)
}

/// Plan 1-click rule creation per `docs/routing-peek.md` §4:
/// if `config.lua` already defines `routing.rules`, return a 1-click copyable Lua
/// snippet instead of clobbering user Lua; otherwise save to `routing.toml`.
pub fn plan_one_click_site_rule(
    config: &OmasiumConfig,
    raw_url: &str,
    scope: SiteRuleScope,
    workspace: impl Into<String>,
    profile: Option<String>,
    focus: Option<ExternalLinkFocus>,
) -> Result<OneClickRulePlan, RoutingError> {
    let rule = build_site_rule_for_url(raw_url, scope, workspace, profile, focus)?;
    if !config.routing.rules.is_empty() {
        let lua_snippet = format_lua_rule_snippet(&rule);
        Ok(OneClickRulePlan::CopyLuaSnippet {
            rule,
            lua_snippet,
            reason:
                "config.lua already defines routing.rules (higher precedence than routing.toml)"
                    .to_owned(),
        })
    } else {
        Ok(OneClickRulePlan::SaveToRoutingToml { rule })
    }
}

/// Format a [`RoutingRuleConfig`] as a single copyable Lua table entry for `config.lua`.
#[must_use]
pub fn format_lua_rule_snippet(rule: &RoutingRuleConfig) -> String {
    let mut fields = Vec::new();
    if let Some(source_app) = &rule.source_app {
        fields.push(format!("source_app = {}", lua_quote(source_app)));
    }
    if let Some(scheme) = &rule.scheme {
        fields.push(format!("scheme = {}", lua_quote(scheme)));
    }
    if let Some(host) = &rule.host {
        fields.push(format!("host = {}", lua_quote(host)));
    }
    if let Some(path) = &rule.path {
        fields.push(format!("path = {}", lua_quote(path)));
    }
    fields.push(format!("workspace = {}", lua_quote(&rule.workspace)));
    if let Some(profile) = &rule.profile {
        fields.push(format!("profile = {}", lua_quote(profile)));
    }
    if let Some(focus) = rule.focus {
        let focus_str = match focus {
            ExternalLinkFocus::Activate => "activate",
            ExternalLinkFocus::Background => "background",
        };
        fields.push(format!("focus = \"{focus_str}\""));
    }
    format!("{{ {} }},", fields.join(", "))
}

fn lua_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Validate a routing rule has at least one matcher and a non-empty workspace target.
pub fn validate_rule(rule: &RoutingRuleConfig) -> Result<(), RoutingError> {
    let has_matcher = rule.host.as_deref().is_some_and(|s| !s.trim().is_empty())
        || rule.path.as_deref().is_some_and(|s| !s.trim().is_empty())
        || rule
            .source_app
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || rule.scheme.as_deref().is_some_and(|s| !s.trim().is_empty());
    if !has_matcher {
        return Err(RoutingError::InvalidRule {
            reason: "routing rule must specify at least one matcher (`host`, `path`, `source_app`, or `scheme`)"
                .to_owned(),
        });
    }
    if rule.workspace.trim().is_empty() {
        return Err(RoutingError::InvalidRule {
            reason: "routing rule requires non-empty `workspace` (e.g. `ginger` or `active`)"
                .to_owned(),
        });
    }
    Ok(())
}

/// Persistent store managing `~/.config/omasium/routing.toml`.
#[derive(Clone, Debug)]
pub struct RoutingTomlStore {
    path: PathBuf,
    ulids: UlidGenerator,
}

impl RoutingTomlStore {
    /// Open a store backed by `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x0A51_0003);
        Self {
            path: path.into(),
            ulids: UlidGenerator::with_seed(nanos ^ (u64::from(std::process::id()) << 32)),
        }
    }

    /// Construct with a deterministic ULID seed for repeatable headless tests.
    #[must_use]
    pub fn with_seed(path: impl Into<PathBuf>, seed: u64) -> Self {
        Self {
            path: path.into(),
            ulids: UlidGenerator::with_seed(seed),
        }
    }

    /// Resolve the default XDG path (`$XDG_CONFIG_HOME/omasium/routing.toml`
    /// or `~/.config/omasium/routing.toml`).
    #[must_use]
    pub fn default_path() -> PathBuf {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("omasium").join("routing.toml");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("omasium")
                .join("routing.toml");
        }
        PathBuf::from("routing.toml")
    }

    /// File path of this `routing.toml` store.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load all persisted rules in order. Returns an empty `Vec` if the file does not exist.
    pub fn load_rules(&self) -> Result<Vec<StoredRoutingRule>, RoutingError> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&self.path).map_err(|source| RoutingError::Io {
            path: self.path.clone(),
            source,
        })?;
        let parsed: RoutingTomlFile =
            toml::from_str(&raw).map_err(|source| RoutingError::TomlParse {
                path: self.path.clone(),
                source,
            })?;
        Ok(parsed.rules)
    }

    /// Atomically persist `rules` to `routing.toml`.
    pub fn save_rules(&self, rules: &[StoredRoutingRule]) -> Result<(), RoutingError> {
        let doc = RoutingTomlFile {
            version: ROUTING_TOML_VERSION,
            rules: rules.to_vec(),
        };
        let mut rendered = String::from(
            "# Omasium UI-saved site routing rules (evaluated below ~/.config/omasium/config.lua).\n",
        );
        rendered.push_str(&toml::to_string_pretty(&doc)?);
        atomic_write_toml(&self.path, &rendered)
    }

    /// Add (or update in-place if an identical matcher already exists) a routing rule.
    pub fn add_rule(
        &mut self,
        rule: RoutingRuleConfig,
        now_wall_ms: u64,
    ) -> Result<StoredRoutingRule, RoutingError> {
        validate_rule(&rule)?;
        let mut rules = self.load_rules()?;

        let normalized = RoutingRuleConfig {
            host: rule
                .host
                .map(|s| s.trim().trim_end_matches('.').to_ascii_lowercase())
                .filter(|s| !s.is_empty()),
            path: rule
                .path
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            source_app: rule
                .source_app
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            scheme: rule
                .scheme
                .map(|s| s.trim().trim_end_matches(':').to_ascii_lowercase())
                .filter(|s| !s.is_empty()),
            workspace: rule.workspace.trim().to_owned(),
            profile: rule
                .profile
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            focus: rule.focus,
        };

        if let Some(existing) = rules.iter_mut().find(|r| r.same_matcher(&normalized)) {
            existing.workspace = normalized.workspace;
            existing.profile = normalized.profile;
            existing.focus = normalized.focus;
            let updated = existing.clone();
            self.save_rules(&rules)?;
            return Ok(updated);
        }

        let id = format!("rt_{}", self.ulids.generate(now_wall_ms));
        let stored = StoredRoutingRule {
            id,
            host: normalized.host,
            path: normalized.path,
            source_app: normalized.source_app,
            scheme: normalized.scheme,
            workspace: normalized.workspace,
            profile: normalized.profile,
            focus: normalized.focus,
        };
        rules.push(stored.clone());
        self.save_rules(&rules)?;
        Ok(stored)
    }

    /// 1-click "Always open this site in…" helper that extracts host (and optional
    /// path prefix glob) from `raw_url` and persists it to `routing.toml`.
    pub fn add_site_rule_for_url(
        &mut self,
        raw_url: &str,
        scope: SiteRuleScope,
        workspace: impl Into<String>,
        profile: Option<String>,
        focus: Option<ExternalLinkFocus>,
        now_wall_ms: u64,
    ) -> Result<StoredRoutingRule, RoutingError> {
        let rule = build_site_rule_for_url(raw_url, scope, workspace, profile, focus)?;
        self.add_rule(rule, now_wall_ms)
    }

    /// Remove a persisted rule by `id`. Returns `true` if a rule was removed.
    pub fn remove_rule(&self, id: &str) -> Result<bool, RoutingError> {
        let mut rules = self.load_rules()?;
        let before = rules.len();
        rules.retain(|r| r.id != id);
        if rules.len() == before {
            return Ok(false);
        }
        self.save_rules(&rules)?;
        Ok(true)
    }
}

fn atomic_write_toml(target: &Path, content: &str) -> Result<(), RoutingError> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.exists() {
        fs::create_dir_all(parent).map_err(|source| RoutingError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = parent.join(format!(".omasium-routing-{pid}-{seq}.tmp"));

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RoutingError::Io {
            path: tmp_path,
            source,
        });
    }

    if let Err(source) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RoutingError::Io {
            path: target.to_path_buf(),
            source,
        });
    }
    Ok(())
}

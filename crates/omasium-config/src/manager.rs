//! `ConfigManager`: lifecycle, validation, atomic reload with last-good retention,
//! provenance (`Default` < `UiOverride` < `LuaFile`), CLI inspection, and global key export.

use crate::actions::{
    EffectiveKeymap, ExportedGlobalKey, KeybindingEntry, is_protected_omarchy_chord,
};
use crate::defaults_template::default_config_template;
use crate::diagnostics::{
    ConfigDiagnostic, ConfigError, DiagnosticKind, ExplainedValue, ValueSource,
};
use crate::parser::parse_and_validate;
use crate::sandbox::{SandboxContext, SandboxLimits, evaluate_lua_config};
use crate::schema::{DEFAULT_PROFILE_NAME, OmasiumConfig};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Active validated configuration snapshot with per-field provenance.
#[derive(Clone, Debug)]
pub struct EffectiveConfig {
    pub config: OmasiumConfig,
    pub provenance: BTreeMap<String, ValueSource>,
    pub user_bound_keys: BTreeSet<String>,
    pub loaded_from: Option<PathBuf>,
    pub loaded_helpers: Vec<PathBuf>,
    pub generation: u64,
}

impl EffectiveConfig {
    /// Returns the provenance for `field`, defaulting to [`ValueSource::Default`].
    #[must_use]
    pub fn source_of(&self, field: &str) -> ValueSource {
        self.provenance
            .get(field)
            .cloned()
            .unwrap_or(ValueSource::Default)
    }

    /// Resolves any dotted field path (e.g. `browsing.default_profile`,
    /// `appearance.rail.visible`, `memory.freeze_after_sec`) into its current
    /// value and provenance (`omasium config get <field>`).
    #[must_use]
    pub fn get_value(&self, field_path: &str) -> Option<ExplainedValue> {
        let root_json = serde_json::to_value(&self.config).ok()?;
        let value = lookup_json_path(&root_json, field_path)?;
        let source = self
            .provenance
            .get(field_path)
            .cloned()
            .or_else(|| {
                // Inherit table-level Lua provenance for nested items such as `sites.github.com`.
                let mut prefix = field_path;
                while let Some((parent, _)) = prefix.rsplit_once('.') {
                    if let Some(src) = self.provenance.get(parent) {
                        return Some(src.clone());
                    }
                    prefix = parent;
                }
                None
            })
            .unwrap_or(ValueSource::Default);
        let managed_by_lua = source.is_lua();
        Some(ExplainedValue {
            field: field_path.to_owned(),
            value,
            source,
            managed_by_lua,
        })
    }

    /// Exports only validated global desktop keybindings for opt-in Hyprland /
    /// Which Key integration (`docs/configuration.md`).
    #[must_use]
    pub fn export_global_keys(&self) -> Vec<ExportedGlobalKey> {
        self.config
            .global_keys
            .iter()
            .map(|(chord, entry)| {
                let collides = is_protected_omarchy_chord(chord) && !entry.override_omarchy;
                ExportedGlobalKey {
                    chord: chord.clone(),
                    label: entry.label.clone(),
                    action: entry.action.clone(),
                    args: entry.args.clone(),
                    available: !collides,
                    unavailable_reason: collides.then(|| {
                        format!(
                            "collides with default Omarchy binding `{chord}` (set override_omarchy = true to replace)"
                        )
                    }),
                }
            })
            .collect()
    }

    /// Builds the full effective keymap (`omasium keys --json`).
    #[must_use]
    pub fn effective_keys(&self) -> EffectiveKeymap {
        let keys = self
            .config
            .keys
            .iter()
            .map(|(chord, action)| KeybindingEntry {
                chord: chord.clone(),
                action: action.clone(),
                from_user: self.user_bound_keys.contains(chord),
            })
            .collect();
        let site_passthrough = self
            .config
            .sites
            .iter()
            .filter(|(_, rule)| !rule.passthrough.is_empty())
            .map(|(host, rule)| (host.clone(), rule.passthrough.clone()))
            .collect();
        EffectiveKeymap {
            keys,
            site_passthrough,
            global_keys: self.export_global_keys(),
        }
    }
}

/// Result of `omasium config check` (dry-run validation without mutating active state).
#[derive(Clone, Debug)]
pub struct CheckResult {
    pub valid: bool,
    pub candidate: Option<EffectiveConfig>,
    pub diagnostics: Vec<ConfigDiagnostic>,
}

/// Workspace profile mapping change detected during an atomic config reload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceProfileChange {
    pub workspace: String,
    pub previous_profile: String,
    pub new_profile: String,
    /// Per `docs/configuration.md`: existing open tabs retain their actual profile;
    /// the new assignment applies strictly to newly opened tabs.
    pub applies_to_new_tabs_only: bool,
}

/// Automation access policy delta detected during an atomic config reload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessPolicyChange {
    /// Tighter access rules (e.g. `ask` -> `deny`) take effect immediately.
    pub tightened_enforce_immediately: bool,
    /// Broader rules (e.g. `deny` -> `ask`) never silently upgrade existing sessions.
    pub broadened_keep_existing_sessions: bool,
    /// Config reload can NEVER approve or consent to a pending client request.
    pub pending_consent_unaffected: bool,
}

/// Structured diff produced when a config reload succeeds atomically.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadDiff {
    pub generation: u64,
    pub workspace_profile_changes: Vec<WorkspaceProfileChange>,
    pub access_policy: AccessPolicyChange,
    pub changed_keys: Vec<String>,
    pub loaded_helpers: Vec<PathBuf>,
}

/// Result of initial configuration loading on startup.
#[derive(Clone, Debug)]
pub struct LoadOutcome {
    pub file_existed: bool,
    pub applied_lua: bool,
    pub diagnostics: Vec<ConfigDiagnostic>,
}

/// Result of an atomic reload attempt (`omasium config reload`).
#[derive(Clone, Debug)]
pub struct ReloadOutcome {
    pub applied: bool,
    pub kept_last_good: bool,
    pub diff: Option<ReloadDiff>,
    pub diagnostics: Vec<ConfigDiagnostic>,
}

/// Result of trying to persist a UI preference override.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiOverrideStatus {
    Applied,
    /// The field is explicitly configured in `config.lua`; UI must direct edits there.
    ShadowedByLua {
        file: PathBuf,
        line: Option<u32>,
    },
}

/// Stateful configuration host managing loading, validation, atomic reloads with
/// last-good retention, provenance, and UI preference layering.
pub struct ConfigManager {
    config_dir: PathBuf,
    config_path: PathBuf,
    ui_prefs_path: PathBuf,
    host_name: String,
    known_profiles: BTreeSet<String>,
    limits: SandboxLimits,
    ui_overrides: BTreeMap<String, serde_json::Value>,
    last_good_lua_source: Option<String>,
    active: EffectiveConfig,
}

impl ConfigManager {
    /// Creates a new manager targeting `config_dir/config.lua` initialized to built-in defaults.
    ///
    /// Starts cleanly with zero config file and `Main` as the known default profile.
    #[must_use]
    pub fn new(config_dir: PathBuf) -> Self {
        let config_path = config_dir.join("config.lua");
        let ui_prefs_path = config_dir.join("ui-preferences.toml");
        let mut known_profiles = BTreeSet::new();
        known_profiles.insert(DEFAULT_PROFILE_NAME.to_owned());

        let active = EffectiveConfig {
            config: OmasiumConfig::default(),
            provenance: BTreeMap::new(),
            user_bound_keys: BTreeSet::new(),
            loaded_from: None,
            loaded_helpers: Vec::new(),
            generation: 0,
        };

        Self {
            config_dir,
            config_path,
            ui_prefs_path,
            host_name: detect_host_name(),
            known_profiles,
            limits: SandboxLimits::default(),
            ui_overrides: BTreeMap::new(),
            last_good_lua_source: None,
            active,
        }
    }

    /// Resolves the user's standard Omasium config directory (`$XDG_CONFIG_HOME/omasium`
    /// or `$HOME/.config/omasium`). Never reads the current repository directory.
    #[must_use]
    pub fn resolve_user_config_dir() -> PathBuf {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("omasium");
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home).join(".config").join("omasium");
        }
        PathBuf::from(".config").join("omasium")
    }

    /// Overrides the config file path (must remain inside or explicitly chosen by user).
    #[must_use]
    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = path;
        self
    }

    /// Sets the `omasium.host` value exposed to Lua config scripts.
    #[must_use]
    pub fn with_host_name(mut self, host: impl Into<String>) -> Self {
        self.host_name = host.into();
        self
    }

    /// Sets custom sandbox resource limits.
    #[must_use]
    pub fn with_limits(mut self, limits: SandboxLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Registers an existing browser profile name (e.g. `"Studio"`) so Lua
    /// workspace/site profile references validate cleanly.
    pub fn register_profile(&mut self, name: impl Into<String>) {
        self.known_profiles.insert(name.into());
    }

    /// Registers multiple known profiles at construction time.
    #[must_use]
    pub fn with_known_profiles<I, S>(mut self, profiles: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for p in profiles {
            self.known_profiles.insert(p.into());
        }
        self
    }

    /// Returns the active configuration file path (`omasium config path`).
    #[must_use]
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Returns the user's Omasium configuration directory.
    #[must_use]
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Returns the currently active validated configuration snapshot.
    #[must_use]
    pub fn active(&self) -> &EffectiveConfig {
        &self.active
    }

    /// Returns the currently active strongly typed `OmasiumConfig`.
    #[must_use]
    pub fn config(&self) -> &OmasiumConfig {
        &self.active.config
    }

    /// Returns the commented starter Lua template (`omasium config defaults`).
    #[must_use]
    pub fn defaults_template() -> &'static str {
        default_config_template()
    }

    /// Loads initial configuration from disk (UI preferences + optional `config.lua`).
    ///
    /// - Missing `config.lua`: starts cleanly on built-in defaults (zero errors).
    /// - Invalid `config.lua`: falls back to safe built-in defaults (plain Main window)
    ///   and returns all structured diagnostics.
    pub fn load_initial(&mut self) -> LoadOutcome {
        let mut diagnostics = Vec::new();

        // Load persisted UI preferences if present (below Lua in precedence).
        if self.ui_prefs_path.exists() {
            match load_ui_prefs_toml(&self.ui_prefs_path) {
                Ok(map) => self.ui_overrides = map,
                Err(diag) => diagnostics.push(diag),
            }
        }

        if !self.config_path.exists() {
            let outcome = parse_and_validate(
                None,
                None,
                None,
                &self.ui_overrides,
                self.ui_prefs_path
                    .exists()
                    .then_some(self.ui_prefs_path.as_path()),
                &self.known_profiles,
            );
            diagnostics.extend(outcome.diagnostics);
            self.active = EffectiveConfig {
                config: outcome.config,
                provenance: outcome.provenance,
                user_bound_keys: outcome.user_bound_keys,
                loaded_from: None,
                loaded_helpers: Vec::new(),
                generation: 1,
            };
            self.last_good_lua_source = None;
            return LoadOutcome {
                file_existed: false,
                applied_lua: false,
                diagnostics,
            };
        }

        let source = match std::fs::read_to_string(&self.config_path) {
            Ok(s) => s,
            Err(err) => {
                diagnostics.push(ConfigDiagnostic::error(
                    DiagnosticKind::IoError,
                    Some(self.config_path.clone()),
                    None,
                    None::<String>,
                    format!("failed to read configuration file: {err}"),
                ));
                return LoadOutcome {
                    file_existed: true,
                    applied_lua: false,
                    diagnostics,
                };
            }
        };

        let check = self.check_source(&source, Some(&self.config_path));
        diagnostics.extend(check.diagnostics);

        if check.valid
            && let Some(mut candidate) = check.candidate
        {
            candidate.generation = 1;
            self.active = candidate;
            self.last_good_lua_source = Some(source);
            LoadOutcome {
                file_existed: true,
                applied_lua: true,
                diagnostics,
            }
        } else {
            // Keep safe built-in defaults (plain Main window) while surfacing all errors.
            LoadOutcome {
                file_existed: true,
                applied_lua: false,
                diagnostics,
            }
        }
    }

    /// Evaluates and validates a candidate Lua source string without changing
    /// active configuration (`omasium config check`).
    #[must_use]
    pub fn check_source(&self, source: &str, file: Option<&Path>) -> CheckResult {
        let sandbox_ctx = SandboxContext {
            config_dir: self.config_dir.clone(),
            host_name: self.host_name.clone(),
            limits: self.limits,
        };

        let eval = match evaluate_lua_config(source, file, &sandbox_ctx) {
            Ok(out) => out,
            Err(diag) => {
                return CheckResult {
                    valid: false,
                    candidate: None,
                    diagnostics: vec![diag],
                };
            }
        };

        let mut diagnostics = eval.warnings;
        let parsed = parse_and_validate(
            Some(&eval.root),
            Some(source),
            file,
            &self.ui_overrides,
            self.ui_prefs_path
                .exists()
                .then_some(self.ui_prefs_path.as_path()),
            &self.known_profiles,
        );
        let has_errors = parsed.has_errors();
        diagnostics.extend(parsed.diagnostics);

        if has_errors {
            CheckResult {
                valid: false,
                candidate: None,
                diagnostics,
            }
        } else {
            CheckResult {
                valid: true,
                candidate: Some(EffectiveConfig {
                    config: parsed.config,
                    provenance: parsed.provenance,
                    user_bound_keys: parsed.user_bound_keys,
                    loaded_from: file.map(Path::to_path_buf),
                    loaded_helpers: eval.loaded_helpers,
                    generation: self.active.generation + 1,
                }),
                diagnostics,
            }
        }
    }

    /// Validates `self.config_path` on disk without mutating active state.
    #[must_use]
    pub fn check_file(&self) -> CheckResult {
        if !self.config_path.exists() {
            let parsed = parse_and_validate(
                None,
                None,
                None,
                &self.ui_overrides,
                self.ui_prefs_path
                    .exists()
                    .then_some(self.ui_prefs_path.as_path()),
                &self.known_profiles,
            );
            let valid = !parsed.has_errors();
            return CheckResult {
                valid,
                candidate: valid.then(|| EffectiveConfig {
                    config: parsed.config,
                    provenance: parsed.provenance,
                    user_bound_keys: parsed.user_bound_keys,
                    loaded_from: None,
                    loaded_helpers: Vec::new(),
                    generation: self.active.generation + 1,
                }),
                diagnostics: parsed.diagnostics,
            };
        }

        match std::fs::read_to_string(&self.config_path) {
            Ok(src) => self.check_source(&src, Some(&self.config_path)),
            Err(err) => CheckResult {
                valid: false,
                candidate: None,
                diagnostics: vec![ConfigDiagnostic::error(
                    DiagnosticKind::IoError,
                    Some(self.config_path.clone()),
                    None,
                    None::<String>,
                    format!("failed to read configuration file: {err}"),
                )],
            },
        }
    }

    /// Atomically validates and reloads configuration from `self.config_path`.
    ///
    /// On any error, retains the last-good active configuration completely untouched
    /// (`docs/configuration.md`).
    pub fn reload(&mut self) -> ReloadOutcome {
        if !self.config_path.exists() {
            let parsed = parse_and_validate(
                None,
                None,
                None,
                &self.ui_overrides,
                self.ui_prefs_path
                    .exists()
                    .then_some(self.ui_prefs_path.as_path()),
                &self.known_profiles,
            );
            if parsed.has_errors() {
                return ReloadOutcome {
                    applied: false,
                    kept_last_good: true,
                    diff: None,
                    diagnostics: parsed.diagnostics,
                };
            }
            let next = EffectiveConfig {
                config: parsed.config,
                provenance: parsed.provenance,
                user_bound_keys: parsed.user_bound_keys,
                loaded_from: None,
                loaded_helpers: Vec::new(),
                generation: self.active.generation + 1,
            };
            let diff = compute_reload_diff(&self.active, &next);
            self.active = next;
            self.last_good_lua_source = None;
            return ReloadOutcome {
                applied: true,
                kept_last_good: false,
                diff: Some(diff),
                diagnostics: parsed.diagnostics,
            };
        }

        let source = match std::fs::read_to_string(&self.config_path) {
            Ok(s) => s,
            Err(err) => {
                return ReloadOutcome {
                    applied: false,
                    kept_last_good: true,
                    diff: None,
                    diagnostics: vec![ConfigDiagnostic::error(
                        DiagnosticKind::IoError,
                        Some(self.config_path.clone()),
                        None,
                        None::<String>,
                        format!("failed to read configuration file: {err}"),
                    )],
                };
            }
        };

        let path = self.config_path.clone();
        self.reload_from_source(&source, Some(&path))
    }

    /// Atomically validates and applies an inline Lua source string, keeping the
    /// last-good active config on any failure.
    pub fn reload_from_source(&mut self, source: &str, file: Option<&Path>) -> ReloadOutcome {
        let check = self.check_source(source, file);
        if !check.valid {
            return ReloadOutcome {
                applied: false,
                kept_last_good: true,
                diff: None,
                diagnostics: check.diagnostics,
            };
        }
        let next = check
            .candidate
            .expect("valid check result always contains candidate");
        let diff = compute_reload_diff(&self.active, &next);
        self.active = next;
        self.last_good_lua_source = Some(source.to_owned());
        ReloadOutcome {
            applied: true,
            kept_last_good: false,
            diff: Some(diff),
            diagnostics: check.diagnostics,
        }
    }

    /// Sets a UI preference override (persisted below Lua precedence).
    ///
    /// If the field is explicitly controlled by `config.lua`, returns
    /// [`UiOverrideStatus::ShadowedByLua`] and leaves user Lua untouched.
    pub fn set_ui_override(
        &mut self,
        field: &str,
        value: serde_json::Value,
    ) -> Result<UiOverrideStatus, ConfigError> {
        if let ValueSource::LuaFile { file, line } = self.active.source_of(field) {
            return Ok(UiOverrideStatus::ShadowedByLua { file, line });
        }

        let prev_val = self.ui_overrides.insert(field.to_owned(), value);
        let reeval = self.recompute_with_current_lua();
        if !reeval {
            // Roll back invalid override cleanly.
            match prev_val {
                Some(old) => {
                    self.ui_overrides.insert(field.to_owned(), old);
                }
                None => {
                    self.ui_overrides.remove(field);
                }
            }
            return Err(ConfigError::InvalidUiOverride {
                field: field.to_owned(),
                reason: "override value failed validation".to_owned(),
            });
        }
        Ok(UiOverrideStatus::Applied)
    }

    /// Persists UI preference overrides to `ui-preferences.toml` (never touching `config.lua`).
    pub fn save_ui_overrides(&self) -> Result<(), ConfigError> {
        if let Some(parent) = self.ui_prefs_path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let toml_str = toml::to_string_pretty(&self.ui_overrides).map_err(|err| {
            ConfigError::InvalidUiOverride {
                field: "<ui_preferences>".to_owned(),
                reason: err.to_string(),
            }
        })?;
        std::fs::write(&self.ui_prefs_path, toml_str).map_err(|source| ConfigError::Io {
            path: self.ui_prefs_path.clone(),
            source,
        })?;
        Ok(())
    }

    /// Removes one UI preference override and persists the updated `ui-preferences.toml`.
    pub fn clear_ui_override(&mut self, field: &str) -> Result<bool, ConfigError> {
        let removed = self.ui_overrides.remove(field).is_some();
        if removed {
            let _ = self.recompute_with_current_lua();
            self.save_ui_overrides()?;
        }
        Ok(removed)
    }

    /// Resets all UI preference overrides cleanly back to built-in defaults / `config.lua`.
    pub fn clear_all_ui_overrides(&mut self) -> Result<usize, ConfigError> {
        let count = self.ui_overrides.len();
        if count > 0 {
            self.ui_overrides.clear();
            let _ = self.recompute_with_current_lua();
            self.save_ui_overrides()?;
        }
        Ok(count)
    }

    /// Snapshot of currently persisted UI preference overrides (sorted by dotted field key).
    #[must_use]
    pub fn ui_overrides(&self) -> &BTreeMap<String, serde_json::Value> {
        &self.ui_overrides
    }

    /// Path to `ui-preferences.toml`.
    #[must_use]
    pub fn ui_prefs_path(&self) -> &Path {
        &self.ui_prefs_path
    }

    /// Ensures `$XDG_CONFIG_HOME/omasium/config.lua` exists (writing the starter template if absent)
    /// and returns its path for opening in the user's editor.
    pub fn ensure_starter_config_lua(&self) -> Result<PathBuf, ConfigError> {
        if !self.config_path.exists() {
            if let Some(parent) = self.config_path.parent() {
                std::fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            std::fs::write(&self.config_path, default_config_template()).map_err(|source| {
                ConfigError::Io {
                    path: self.config_path.clone(),
                    source,
                }
            })?;
        }
        Ok(self.config_path.clone())
    }

    /// Explains where one setting came from (`omasium config get <field>`).
    #[must_use]
    pub fn get_value(&self, field_path: &str) -> Option<ExplainedValue> {
        self.active.get_value(field_path)
    }

    /// Serializes effective configuration and provenance as JSON (`omasium config show --json`).
    #[must_use]
    pub fn show_json(&self) -> serde_json::Value {
        serde_json::json!({
            "path": self.config_path,
            "loaded_from": self.active.loaded_from,
            "generation": self.active.generation,
            "config": self.active.config,
            "sources": self.active.provenance,
        })
    }

    /// Lists effective bindings including site passthroughs and global keys (`omasium keys --json`).
    #[must_use]
    pub fn effective_keys(&self) -> EffectiveKeymap {
        self.active.effective_keys()
    }

    /// Exports validated global desktop bindings for Hyprland / Which Key.
    #[must_use]
    pub fn export_global_keys(&self) -> Vec<ExportedGlobalKey> {
        self.active.export_global_keys()
    }

    fn recompute_with_current_lua(&mut self) -> bool {
        if let Some(src) = self.last_good_lua_source.clone() {
            let file = self.active.loaded_from.clone();
            let check = self.check_source(&src, file.as_deref());
            if let Some(candidate) = check.candidate
                && check.valid
            {
                self.active = candidate;
                return true;
            }
            false
        } else {
            let parsed = parse_and_validate(
                None,
                None,
                None,
                &self.ui_overrides,
                self.ui_prefs_path
                    .exists()
                    .then_some(self.ui_prefs_path.as_path()),
                &self.known_profiles,
            );
            if parsed.has_errors() {
                return false;
            }
            self.active = EffectiveConfig {
                config: parsed.config,
                provenance: parsed.provenance,
                user_bound_keys: parsed.user_bound_keys,
                loaded_from: None,
                loaded_helpers: Vec::new(),
                generation: self.active.generation + 1,
            };
            true
        }
    }
}

fn compute_reload_diff(prev: &EffectiveConfig, next: &EffectiveConfig) -> ReloadDiff {
    let mut workspace_profile_changes = Vec::new();
    for ws in &next.config.workspaces {
        let next_prof = ws
            .profile
            .as_deref()
            .unwrap_or(next.config.browsing.default_profile.as_str());
        if let Some(prev_prof) = prev.config.workspace_profile(&ws.name)
            && prev_prof != next_prof
        {
            workspace_profile_changes.push(WorkspaceProfileChange {
                workspace: ws.name.clone(),
                previous_profile: prev_prof.to_owned(),
                new_profile: next_prof.to_owned(),
                applies_to_new_tabs_only: true,
            });
        }
    }

    let prev_access = prev.config.automation.default_access;
    let next_access = next.config.automation.default_access;
    let access_policy = AccessPolicyChange {
        tightened_enforce_immediately: next_access.is_tighter_than(prev_access),
        broadened_keep_existing_sessions: prev_access.is_tighter_than(next_access),
        pending_consent_unaffected: true,
    };

    let mut changed_keys = Vec::new();
    let all_chords: BTreeSet<&String> = prev
        .config
        .keys
        .keys()
        .chain(next.config.keys.keys())
        .collect();
    for chord in all_chords {
        if prev.config.keys.get(chord) != next.config.keys.get(chord) {
            changed_keys.push(chord.clone());
        }
    }

    ReloadDiff {
        generation: next.generation,
        workspace_profile_changes,
        access_policy,
        changed_keys,
        loaded_helpers: next.loaded_helpers.clone(),
    }
}

fn load_ui_prefs_toml(
    path: &Path,
) -> Result<BTreeMap<String, serde_json::Value>, ConfigDiagnostic> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        ConfigDiagnostic::warning(
            DiagnosticKind::IoError,
            Some(path.to_path_buf()),
            None,
            None::<String>,
            format!("failed to read UI preferences file: {err}"),
        )
    })?;
    let parsed: BTreeMap<String, toml::Value> = toml::from_str(&text).map_err(|err| {
        ConfigDiagnostic::warning(
            DiagnosticKind::SyntaxError,
            Some(path.to_path_buf()),
            None,
            None::<String>,
            format!("malformed UI preferences TOML (ignoring): {err}"),
        )
    })?;
    let mut out = BTreeMap::new();
    for (k, v) in parsed {
        if let Ok(jv) = serde_json::to_value(v) {
            out.insert(k, jv);
        }
    }
    Ok(out)
}

fn lookup_json_path(root: &serde_json::Value, path: &str) -> Option<serde_json::Value> {
    if let Some(site) = path.strip_prefix("sites.") {
        for suffix in [".reader.auto", ".styler.auto"] {
            if let Some(host) = site.strip_suffix(suffix) {
                return lookup_json_path(root.get("sites")?.get(host)?, &suffix[1..]);
            }
        }
    }
    let mut current = root;
    for seg in path.split('.') {
        match current {
            serde_json::Value::Object(map) => {
                current = map.get(seg)?;
            }
            serde_json::Value::Array(arr) => {
                let idx: usize = seg.parse().ok()?;
                current = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(current.clone())
}

fn detect_host_name() -> String {
    if let Ok(name) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_owned())
}

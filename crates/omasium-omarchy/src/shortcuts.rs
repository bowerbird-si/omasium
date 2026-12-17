//! Validated Which Key / Omarchy Global Shortcut Export (`BWB-1542`).
//!
//! Converts validated [`GlobalKeyBinding`] entries from `omasium-config` plus
//! Omasium's built-in Little Omasium defaults (`Super+Alt+B`, `Super+Ctrl+B`) into
//! structured Which Key JSON and Omarchy Hyprland Lua `o.bind(...)` definitions.
//!
//! Safety invariants (`docs/configuration.md`, `docs/features.md`, `docs/routing-peek.md`):
//! - Compositor evaluates ZERO user browser Lua; it consumes only validated exported data.
//! - `Super+0`..=`Super+9` (compositor workspace digits) are NEVER claimed, even if
//!   `override_omarchy = true` is requested.
//! - Protected Omarchy chords (`Super+Shift+B`, `Super+Shift+Alt+B`, `Super+Ctrl+X`,
//!   `Super+O`, `Super+Shift+O`) remain untouched unless explicitly opted in.

use crate::error::OmarchyError;
use omasium_config::{
    EffectiveConfig, GlobalKeyConfig, NormalizedChord, OmasiumConfig, is_protected_omarchy_chord,
    is_valid_action, parse_chord,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Type alias aligning desktop integration code with `omasium_config::GlobalKeyConfig`.
pub type GlobalKeyBinding = GlobalKeyConfig;

/// Export format version for Which Key / Omarchy global shortcut bundles.
pub const WHICH_KEY_EXPORT_VERSION: u32 = 1;

/// Maximum label length before Omarchy's keybindings menu elides rows (`media.lua` note).
pub const MAX_WHICH_KEY_LABEL_LEN: usize = 72;

/// One validated global shortcut ready for Omarchy Hyprland / Which Key registration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhichKeyEntry {
    /// Canonical chord string (e.g. `"Super+Alt+B"`).
    pub chord: String,
    /// Omarchy Hyprland Lua chord syntax (e.g. `"SUPER + ALT + B"`).
    pub hyprland_chord: String,
    /// Human-readable label displayed in Which Key.
    pub label: String,
    /// Validated Omasium action ID (e.g. `"peek.open"` or `"user.review_queue"`).
    pub action: String,
    /// Non-interactive CLI command invoked by Hyprland.
    pub command: String,
    /// Whether this entry comes from Omasium's built-in defaults (`Super+Alt+B` / `Super+Ctrl+B`).
    pub is_default: bool,
}

/// Diagnostic record explaining why a configured global shortcut was not exported.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedShortcut {
    pub raw_chord: String,
    pub label: String,
    pub action: String,
    pub reason: String,
}

/// Complete validated shortcut bundle exported to Which Key / Hyprland.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhichKeyExport {
    pub version: u32,
    pub entries: Vec<WhichKeyEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedShortcut>,
}

impl WhichKeyExport {
    /// Serialize the validated Which Key bundle as JSON.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Render validated Omarchy 4.6+ Hyprland Lua `o.bind(...)` declarations.
    #[must_use]
    pub fn render_omarchy_lua(&self) -> String {
        let mut out = String::from(
            "-- Omasium global shortcuts for Omarchy Hyprland / Which Key\n\
             -- Generated from validated configuration; compositor never runs browser Lua.\n",
        );
        for entry in &self.entries {
            out.push_str(&format!(
                "o.bind(\"{}\", \"{}\", \"{}\")\n",
                lua_escape(&entry.hyprland_chord),
                lua_escape(&entry.label),
                lua_escape(&entry.command),
            ));
        }
        out
    }

    /// Look up an exported entry by canonical chord (case-insensitive).
    #[must_use]
    pub fn find_by_chord(&self, chord: &str) -> Option<&WhichKeyEntry> {
        let target = parse_chord(chord)
            .map(|c| c.canonical_string())
            .unwrap_or_else(|_| chord.to_owned());
        self.entries
            .iter()
            .find(|e| e.chord.eq_ignore_ascii_case(&target))
    }
}

/// Returns true if a normalized chord is a bare `Super+0`..=`Super+9` compositor digit chord.
///
/// Hyprland owns `Super+digits` unconditionally (`docs/implementation.md` Phase 6.4).
#[must_use]
pub fn is_reserved_super_digit(chord: &NormalizedChord) -> bool {
    chord.super_key
        && !chord.ctrl
        && !chord.alt
        && !chord.shift
        && chord.key.len() == 1
        && chord.key.as_bytes()[0].is_ascii_digit()
}

/// Format a [`NormalizedChord`] in Omarchy's `o.bind("SUPER + ALT + B", ...)` syntax.
#[must_use]
pub fn format_omarchy_hyprland_chord(chord: &NormalizedChord) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(5);
    if chord.super_key {
        parts.push("SUPER".to_owned());
    }
    if chord.ctrl {
        parts.push("CTRL".to_owned());
    }
    if chord.alt {
        parts.push("ALT".to_owned());
    }
    if chord.shift {
        parts.push("SHIFT".to_owned());
    }
    let key = match chord.key.as_str() {
        "Enter" => "RETURN".to_owned(),
        "Escape" => "ESCAPE".to_owned(),
        "Space" => "SPACE".to_owned(),
        "Tab" => "TAB".to_owned(),
        "Backspace" => "BACKSPACE".to_owned(),
        "Delete" => "Delete".to_owned(),
        "," => "comma".to_owned(),
        "." => "period".to_owned(),
        "/" => "slash".to_owned(),
        "\\" => "backslash".to_owned(),
        other => other.to_ascii_uppercase(),
    };
    parts.push(key);
    parts.join(" + ")
}

/// Return Omasium's built-in Little Omasium global shortcuts (`docs/routing-peek.md` §2.1):
/// - `Super+Alt+B` -> `omasium --peek`
/// - `Super+Ctrl+B` -> `omasium --peek --clipboard`
#[must_use]
pub fn default_omarchy_global_shortcuts(peek_enabled: bool) -> Vec<WhichKeyEntry> {
    if !peek_enabled {
        return Vec::new();
    }
    vec![
        WhichKeyEntry {
            chord: "Super+Alt+B".to_owned(),
            hyprland_chord: "SUPER + ALT + B".to_owned(),
            label: "Little Omasium".to_owned(),
            action: "peek.open".to_owned(),
            command: "omasium --peek".to_owned(),
            is_default: true,
        },
        WhichKeyEntry {
            chord: "Super+Ctrl+B".to_owned(),
            hyprland_chord: "SUPER + CTRL + B".to_owned(),
            label: "Little Omasium (clipboard)".to_owned(),
            action: "peek.open_clipboard".to_owned(),
            command: "omasium --peek --clipboard".to_owned(),
            is_default: true,
        },
    ]
}

/// Export validated Which Key shortcuts directly from an [`EffectiveConfig`].
#[must_use]
pub fn export_which_key_from_effective(effective: &EffectiveConfig) -> WhichKeyExport {
    export_which_key_from_config(&effective.config)
}

/// Export validated Which Key shortcuts directly from an [`OmasiumConfig`].
#[must_use]
pub fn export_which_key_from_config(config: &OmasiumConfig) -> WhichKeyExport {
    let user_commands: BTreeSet<String> = config.commands.keys().cloned().collect();
    export_which_key_shortcuts(&config.global_keys, &user_commands, config.peek.enabled)
}

/// Validate and export user-configured [`GlobalKeyBinding`] entries merged with
/// Omasium's default Little Omasium shortcuts (`Super+Alt+B`, `Super+Ctrl+B`).
#[must_use]
pub fn export_which_key_shortcuts(
    global_keys: &BTreeMap<String, GlobalKeyBinding>,
    user_commands: &BTreeSet<String>,
    include_peek_defaults: bool,
) -> WhichKeyExport {
    let mut by_chord: BTreeMap<String, WhichKeyEntry> = BTreeMap::new();
    for def in default_omarchy_global_shortcuts(include_peek_defaults) {
        by_chord.insert(def.chord.clone(), def);
    }

    let mut skipped = Vec::new();
    for (raw_chord, binding) in global_keys {
        match validate_single_binding(raw_chord, binding, user_commands) {
            Ok(entry) => {
                by_chord.insert(entry.chord.clone(), entry);
            }
            Err(reason) => {
                skipped.push(SkippedShortcut {
                    raw_chord: raw_chord.clone(),
                    label: binding.label.clone(),
                    action: binding.action.clone(),
                    reason,
                });
            }
        }
    }

    WhichKeyExport {
        version: WHICH_KEY_EXPORT_VERSION,
        entries: by_chord.into_values().collect(),
        skipped,
    }
}

/// Strictly validate a single global binding, returning an [`OmarchyError`] on failure.
pub fn validate_global_binding(
    raw_chord: &str,
    binding: &GlobalKeyBinding,
    user_commands: &BTreeSet<String>,
) -> Result<WhichKeyEntry, OmarchyError> {
    validate_single_binding(raw_chord, binding, user_commands)
        .map_err(OmarchyError::InvalidShortcut)
}

fn validate_single_binding(
    raw_chord: &str,
    binding: &GlobalKeyBinding,
    user_commands: &BTreeSet<String>,
) -> Result<WhichKeyEntry, String> {
    let parsed = parse_chord(raw_chord)?;
    let canonical = parsed.canonical_string();

    if is_reserved_super_digit(&parsed) {
        return Err(format!(
            "`{canonical}` is reserved for Hyprland compositor workspaces and can never be claimed by Omasium"
        ));
    }

    if is_protected_omarchy_chord(&canonical) && !binding.override_omarchy {
        return Err(format!(
            "`{canonical}` collides with a default Omarchy binding (set override_omarchy = true to replace)"
        ));
    }

    let label = binding.label.trim();
    if label.is_empty() {
        return Err(format!(
            "global shortcut `{canonical}` requires a non-empty label"
        ));
    }
    if label.chars().any(char::is_control) {
        return Err(format!(
            "global shortcut `{canonical}` label contains control characters"
        ));
    }
    if label.chars().count() > MAX_WHICH_KEY_LABEL_LEN {
        return Err(format!(
            "global shortcut `{canonical}` label exceeds {MAX_WHICH_KEY_LABEL_LEN} characters"
        ));
    }

    let action = binding.action.trim();
    if !is_valid_action(action, user_commands) {
        return Err(format!(
            "global shortcut `{canonical}` references unknown action `{action}`"
        ));
    }
    if action.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "global shortcut `{canonical}` action `{action}` contains whitespace or control chars"
        ));
    }

    let command = build_cli_command(action, &binding.args)?;

    Ok(WhichKeyEntry {
        chord: canonical,
        hyprland_chord: format_omarchy_hyprland_chord(&parsed),
        label: label.to_owned(),
        action: action.to_owned(),
        command,
        is_default: false,
    })
}

fn build_cli_command(
    action: &str,
    args: &BTreeMap<String, serde_json::Value>,
) -> Result<String, String> {
    if args.is_empty() {
        let direct = match action {
            "peek.open" => Some("omasium --peek"),
            "peek.open_clipboard" => Some("omasium --peek --clipboard"),
            "window.new" => Some("omasium --new-window"),
            "window.new_private" => Some("omasium --private"),
            _ => None,
        };
        if let Some(cmd) = direct {
            return Ok(cmd.to_owned());
        }
        return Ok(format!("omasium call {action}"));
    }

    let json = serde_json::to_string(args)
        .map_err(|e| format!("failed to serialize args for `{action}`: {e}"))?;
    Ok(format!(
        "omasium call {action} --args '{}'",
        shell_single_quote_escape(&json)
    ))
}

fn shell_single_quote_escape(raw: &str) -> String {
    raw.replace('\'', "'\\''")
}

fn lua_escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

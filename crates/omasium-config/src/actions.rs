//! Built-in action catalog, key chord normalization, default bindings, and
//! validated Hyprland / Which Key global binding export.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Complete set of built-in Omasium action IDs referenced across `docs/*.md`.
pub const BUILTIN_ACTIONS: &[&str] = &[
    // Navigation & tabs
    "devtools.toggle",
    "tab.open",
    "tab.open_beside",
    "tab.close",
    "tab.close_children",
    "tab.reopen",
    "tab.reload",
    "tab.back",
    "tab.forward",
    "tab.stop",
    "tab.list",
    "tab.focus_next",
    "tab.focus_prev",
    "tab.mru_cycle",
    "tab.mru_cycle_prev",
    "tab.move",
    "tab.reorder",
    "tab.mute",
    "tab.pip",
    "tab.freeze",
    "tab.wake",
    "tab.hibernate",
    "tab.keep_awake",
    "tab.detach",
    "tab.attach",
    "tab.split",
    "tab.unsplit",
    "tab.swap_panes",
    "tab.flip_split",
    "tab.focus_pane",
    "tab.focus_pane_prev",
    "tab.focus_pane_next",
    "tab.copy_url",
    "tab.share",
    "tab.lend",
    // Chrome, rail, palette & panels
    "rail.toggle",
    "details.toggle",
    "panel.toggle",
    "panel.open",
    "panel.open_about",
    "panel.open_note",
    "panel.open_read",
    "panel.open_saved",
    "panel.open_agent",
    "panel.maximize",
    "panel.restore",
    "panel.toggle_maximize",
    "panel.search_transcript",
    "palette.open",
    "palette.commands",
    "palette.address",
    "shortcuts.guide",
    "overview.toggle",
    "find.open",
    "zoom.in",
    "zoom.out",
    "zoom.reset",
    "focus.cycle_region",
    "focus.cycle_region_prev",
    // Windows & peek
    "window.new",
    "window.new_private",
    "window.close",
    "window.list",
    "window.fullscreen_toggle",
    "window.pip_toggle",
    "peek.open",
    "peek.open_clipboard",
    "peek.promote",
    "peek.close",
    // Workspaces & organization
    "workspace.switcher",
    "workspace.next",
    "workspace.prev",
    "workspace.stash_tabs",
    "workspace.undo_stash",
    "organization.snapshot",
    "organization.apply",
    "organization.undo",
    "folder.create",
    "folder.rename",
    "folder.move",
    "folder.reorder",
    "folder.toggle",
    "folder.delete",
    "folder.reset_pins",
    "folder.hibernate",
    "folder.sync_items",
    "pin.add",
    "pin.remove",
    "pin.set_home",
    "pin.reset",
    "pin.move",
    "global_pin.add",
    "global_pin.remove",
    "global_pin.reorder",
    "global_pin.set_profile",
    // Reader & reading list
    "reader.toggle",
    "reader.view",
    "reader.mode",
    "reader.font_size",
    "reader.font_size_inc",
    "reader.font_size_dec",
    "page.copy_markdown",
    "page.copy_full_markdown",
    "page.extract_markdown",
    "reading_list.save",
    "reading_list.open",
    "reading_list.list",
    "reading_list.search",
    "reading_list.status",
    "reading_list.delete",
    // Archive, bookmarks, notes, downloads, media
    "archive.open",
    "archive.visited",
    "archive.reading_list",
    "archive.saved",
    "archive.notes",
    "archive.downloads",
    "bookmark.toggle",
    "bookmark.add",
    "bookmark.list",
    "bookmark.import",
    "bookmark.export",
    "note.open",
    "note.append_selection",
    "note.open_editor",
    "downloads.list",
    "downloads.copy_latest_path",
    "downloads.cancel",
    "downloads.open",
    "media.list",
    "media.mute",
    "media.play_pause",
    "pip.toggle",
    "pip.close",
    // Shield, auth, extensions, vault
    "shield.status",
    "shield.set",
    "shield.allow",
    "shield.zap",
    "shield.lists_update",
    "vault.autofill",
    "ext.list",
    "ext.install",
    "ext.enable",
    "ext.disable",
    "ext.pin",
    "ext.unpin",
    "ext.update",
    "ext.remove",
    // Sync, memory, routing, lenses
    "sync.status",
    "sync.now",
    "sync.pair",
    "sync.unpair",
    "sync.send_tab",
    "sync.pull_workspace",
    "sync.export",
    "sync.import",
    "profile.transfer",
    "memory.overview",
    "route.test",
    "route.list",
    "route.add",
    "route.remove",
    "lens.toggle",
    "lens.status",
    "lens.list",
    "lens.play_pause",
    "lens.seek_rel",
    "lens.step_rate",
    "lens.toggle_cc",
    "lens.toggle_mute",
    // Supervision & CLI
    "cli.next_tab",
    "cli.prev_tab",
    "cli.take_over",
    "cli.disconnect",
    "cli.inspect_request",
    // Configuration
    "config.reload",
    "config.check",
    "config.path",
];

/// Omarchy default Hyprland compositor chords that must not be overridden
/// silently unless explicitly opted into (`docs/configuration.md`, `docs/plan.md`).
pub const OMARCHY_PROTECTED_GLOBAL_CHORDS: &[&str] = &[
    "Super+Shift+B",
    "Super+Shift+Alt+B",
    "Super+Ctrl+X",
    "Super+O",
    "Super+Shift+O",
    "Super+1",
    "Super+2",
    "Super+3",
    "Super+4",
    "Super+5",
    "Super+6",
    "Super+7",
    "Super+8",
    "Super+9",
];

/// Returns whether an action ID is a known built-in action.
#[must_use]
pub fn is_builtin_action(action: &str) -> bool {
    BUILTIN_ACTIONS.contains(&action)
}

/// Returns whether an action ID is valid given the set of user command short names.
///
/// User-defined commands are always addressed as `user.<name>` (`docs/configuration.md`).
#[must_use]
pub fn is_valid_action(action: &str, user_commands: &BTreeSet<String>) -> bool {
    if is_builtin_action(action) {
        return true;
    }
    if let Some(short_name) = action.strip_prefix("user.") {
        return user_commands.contains(short_name);
    }
    false
}

/// Built-in default keyboard map (`docs/plan.md`, `docs/right-panel.md`,
/// `docs/reader.md`, `docs/windows.md`, `docs/downloads-media.md`,
/// `docs/auth-extensions.md`).
#[must_use]
pub fn default_keybindings() -> BTreeMap<String, String> {
    let entries: &[(&str, &str)] = &[
        ("Ctrl+T", "tab.open"),
        ("Ctrl+W", "tab.close"),
        ("Ctrl+R", "tab.reload"),
        ("Ctrl+K", "palette.open"),
        ("Ctrl+Shift+P", "palette.commands"),
        ("Ctrl+L", "palette.address"),
        ("Ctrl+Tab", "tab.mru_cycle"),
        ("Ctrl+Shift+Tab", "tab.mru_cycle_prev"),
        ("Ctrl+PageUp", "tab.focus_prev"),
        ("Ctrl+PageDown", "tab.focus_next"),
        ("Ctrl+Shift+PageUp", "workspace.prev"),
        ("Ctrl+Shift+PageDown", "workspace.next"),
        ("Alt+Left", "tab.back"),
        ("Alt+Right", "tab.forward"),
        ("Alt+Up", "cli.prev_tab"),
        ("Alt+Down", "cli.next_tab"),
        ("Alt+T", "cli.take_over"),
        ("Alt+X", "cli.disconnect"),
        ("Ctrl+Shift+S", "tab.lend"),
        ("Ctrl+Shift+B", "rail.toggle"),
        ("Ctrl+Shift+.", "details.toggle"),
        ("Ctrl+Alt+B", "panel.toggle"),
        ("Ctrl+Alt+E", "panel.toggle_maximize"),
        ("Ctrl+Alt+N", "panel.open_note"),
        ("Ctrl+Alt+A", "panel.open_agent"),
        ("Ctrl+Shift+J", "workspace.switcher"),
        ("Ctrl+Shift+A", "overview.toggle"),
        ("Ctrl+Shift+O", "tab.detach"),
        ("Ctrl+Shift+I", "devtools.toggle"),
        ("Ctrl+Alt+I", "tab.attach"),
        ("Ctrl+N", "window.new"),
        ("Ctrl+Shift+T", "tab.reopen"),
        ("Ctrl+Shift+V", "tab.split"),
        ("Ctrl+Alt+Left", "tab.focus_pane_prev"),
        ("Ctrl+Alt+Right", "tab.focus_pane_next"),
        ("Ctrl+Alt+X", "tab.swap_panes"),
        ("Ctrl+Alt+/", "tab.flip_split"),
        ("Ctrl+Alt+U", "tab.unsplit"),
        ("Ctrl+Alt+R", "reader.toggle"),
        ("Ctrl+Alt+M", "reader.view"),
        ("Ctrl+Shift+M", "page.copy_markdown"),
        ("Ctrl+Alt+D", "reading_list.save"),
        ("Ctrl+Shift+D", "details.toggle"),
        ("Ctrl+Shift+L", "reading_list.open"),
        ("Ctrl+D", "bookmark.toggle"),
        ("Ctrl+H", "archive.open"),
        ("Ctrl+J", "archive.downloads"),
        ("Alt+Shift+M", "tab.mute"),
        ("Ctrl+Alt+P", "tab.pip"),
        ("Ctrl+Shift+\\", "vault.autofill"),
        ("Ctrl+Shift+?", "shortcuts.guide"),
        ("F6", "focus.cycle_region"),
        ("Shift+F6", "focus.cycle_region_prev"),
        ("F11", "window.fullscreen_toggle"),
    ];
    entries
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// Canonical normalized representation of a keybinding chord.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NormalizedChord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub key: String,
}

impl NormalizedChord {
    /// Canonical string form such as `Ctrl+Shift+Y` or `Super+Alt+B`.
    #[must_use]
    pub fn canonical_string(&self) -> String {
        let mut parts = Vec::with_capacity(5);
        if self.super_key {
            parts.push("Super");
        }
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        parts.push(self.key.as_str());
        parts.join("+")
    }
}

/// Parses and normalizes a key chord string (e.g. `"Shift+Ctrl+y"` -> `"Ctrl+Shift+Y"`).
///
/// Handles `+` as the final key cleanly (e.g. `"Ctrl++"` or `"Ctrl+Plus"`).
pub fn parse_chord(raw: &str) -> Result<NormalizedChord, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("key chord cannot be empty".to_owned());
    }

    // Split modifier tokens while preserving a literal trailing '+' key (e.g. "Ctrl++").
    let mut tokens: Vec<&str> = Vec::new();
    if let Some(prefix) = trimmed.strip_suffix("++") {
        if !prefix.is_empty() {
            tokens.extend(prefix.split('+'));
        }
        tokens.push("+");
    } else if trimmed == "+" {
        tokens.push("+");
    } else {
        tokens.extend(trimmed.split('+'));
    }

    if tokens.is_empty() || tokens.iter().any(|t| t.trim().is_empty()) {
        return Err(format!("malformed key chord `{raw}`"));
    }

    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut super_key = false;
    let mut key_token: Option<String> = None;

    for (idx, tok) in tokens.iter().enumerate() {
        let part = tok.trim();
        let is_last = idx + 1 == tokens.len();
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" if !is_last => {
                if ctrl {
                    return Err(format!("duplicate modifier `Ctrl` in `{raw}`"));
                }
                ctrl = true;
            }
            "alt" | "meta" if !is_last => {
                if alt {
                    return Err(format!("duplicate modifier `Alt` in `{raw}`"));
                }
                alt = true;
            }
            "shift" if !is_last => {
                if shift {
                    return Err(format!("duplicate modifier `Shift` in `{raw}`"));
                }
                shift = true;
            }
            "super" | "mod4" | "win" | "cmd" | "gui" if !is_last => {
                if super_key {
                    return Err(format!("duplicate modifier `Super` in `{raw}`"));
                }
                super_key = true;
            }
            _ if is_last => {
                let normalized_key = normalize_key_name(part)?;
                key_token = Some(normalized_key);
            }
            other => {
                return Err(format!("unknown modifier `{other}` in key chord `{raw}`"));
            }
        }
    }

    let key = key_token.ok_or_else(|| format!("missing primary key in chord `{raw}`"))?;

    Ok(NormalizedChord {
        ctrl,
        alt,
        shift,
        super_key,
        key,
    })
}

fn normalize_key_name(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("key name cannot be empty".to_owned());
    }
    let lower = raw.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "ctrl" | "control" | "alt" | "meta" | "shift" | "super" | "mod4" => {
            return Err(format!(
                "key chord must end with a non-modifier key, got `{raw}`"
            ));
        }
        "space" => "Space".to_owned(),
        "tab" => "Tab".to_owned(),
        "enter" | "return" => "Enter".to_owned(),
        "esc" | "escape" => "Escape".to_owned(),
        "backspace" | "bs" => "Backspace".to_owned(),
        "del" | "delete" => "Delete".to_owned(),
        "ins" | "insert" => "Insert".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" | "pgup" => "PageUp".to_owned(),
        "pagedown" | "pgdn" => "PageDown".to_owned(),
        "left" | "←" => "Left".to_owned(),
        "right" | "→" => "Right".to_owned(),
        "up" | "↑" => "Up".to_owned(),
        "down" | "↓" => "Down".to_owned(),
        "plus" => "+".to_owned(),
        "minus" => "-".to_owned(),
        "comma" => ",".to_owned(),
        "period" | "dot" => ".".to_owned(),
        "slash" => "/".to_owned(),
        "backslash" => "\\".to_owned(),
        other if other.starts_with('f') && other.len() >= 2 => {
            if let Ok(num) = other[1..].parse::<u8>()
                && (1..=24).contains(&num)
            {
                format!("F{num}")
            } else {
                return Err(format!("invalid key name `{raw}`"));
            }
        }
        other if other.chars().count() == 1 => {
            let ch = other.chars().next().expect("single char");
            if ch.is_ascii_alphabetic() {
                ch.to_ascii_uppercase().to_string()
            } else if ch.is_ascii_graphic() {
                ch.to_string()
            } else {
                return Err(format!("unsupported key character `{raw}`"));
            }
        }
        _ => return Err(format!("unrecognized key name `{raw}`")),
    };
    Ok(canonical)
}

/// Returns whether a canonical chord collides with a protected Omarchy binding.
#[must_use]
pub fn is_protected_omarchy_chord(canonical_chord: &str) -> bool {
    OMARCHY_PROTECTED_GLOBAL_CHORDS
        .iter()
        .any(|c| c.eq_ignore_ascii_case(canonical_chord))
}

/// Validated global desktop shortcut exported for opt-in Hyprland / Which Key
/// integration (`docs/configuration.md`).
///
/// The compositor reads only this validated data structure and never evaluates Lua.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedGlobalKey {
    pub chord: String,
    pub label: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub args: BTreeMap<String, serde_json::Value>,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

/// Single effective in-browser keybinding entry (`omasium keys --json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeybindingEntry {
    pub chord: String,
    pub action: String,
    pub from_user: bool,
}

/// Complete effective bindings snapshot (`omasium keys --json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveKeymap {
    pub keys: Vec<KeybindingEntry>,
    pub site_passthrough: BTreeMap<String, Vec<String>>,
    pub global_keys: Vec<ExportedGlobalKey>,
}

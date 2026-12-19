//! Complete schema parser, validator, and provenance builder for `OmasiumConfig`.

use crate::actions::{is_builtin_action, is_protected_omarchy_chord, is_valid_action, parse_chord};
use crate::diagnostics::{ConfigDiagnostic, DiagnosticKind, ValueSource};
use crate::sandbox::{LuaTable, LuaVal};
use crate::schema::{
    AutomationDefaultAccess, AutoplayPolicy, CleanupConfig, CleanupMode, CleanupProtection,
    ExternalLinkFocus, GlobalKeyConfig, HistoryExcerptsMode, MprisPrivateMode, OmasiumConfig,
    PanelDockMode, PanelTab, PasskeyHardwareHost, PeekEscCloses, PipAutoMode, PipCorner,
    ProtectPinnedMode, RailNumbersMode, ReaderCopyFormat, ReaderDefaultMode, ReaderFontFamily,
    ReadingListAssetsMode, RoutingAmbiguousPolicy, RoutingInternalPolicy, RoutingRuleConfig,
    SUPPORTED_CONFIG_VERSION, ShieldMode, SiteMemoryPolicy, SiteReaderConfig, SplitAxis,
    SyncAssetsMode, SyncMode, SyncOpenTabsMode, TabDetailsMode, TopbarMode, UserCommandConfig,
    VaultBackend, WorkspaceConfig, WorkspaceDesktopConfig, WorkspacePinConfig,
    WorkspaceProjectConfig, parse_duration_secs, validate_reader_measure,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Parsed and validated configuration candidate together with provenance and diagnostics.
#[derive(Clone, Debug)]
pub struct ParseOutcome {
    pub config: OmasiumConfig,
    pub provenance: BTreeMap<String, ValueSource>,
    pub user_bound_keys: BTreeSet<String>,
    pub diagnostics: Vec<ConfigDiagnostic>,
}

impl ParseOutcome {
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(ConfigDiagnostic::is_error)
    }
}

/// Parses a materialized Lua root table on top of defaults + optional UI overrides,
/// collecting ALL diagnostics across the entire configuration candidate.
pub fn parse_and_validate(
    root: Option<&LuaTable>,
    source_text: Option<&str>,
    source_file: Option<&Path>,
    ui_overrides: &BTreeMap<String, serde_json::Value>,
    ui_override_file: Option<&Path>,
    known_profiles: &BTreeSet<String>,
) -> ParseOutcome {
    let mut ctx = ParserCtx {
        config: OmasiumConfig::default(),
        provenance: BTreeMap::new(),
        user_bound_keys: BTreeSet::new(),
        diagnostics: Vec::new(),
        source_text,
        source_file: source_file.map(Path::to_path_buf),
        known_profiles,
    };

    // Layer 1: UI preferences (above Default, below LuaFile).
    apply_ui_overrides(&mut ctx, ui_overrides, ui_override_file);

    // Layer 2: Explicit Lua configuration (highest precedence).
    if let Some(table) = root {
        parse_root_table(&mut ctx, table);
    }

    // Final cross-field validation (profiles, workspaces, actions, keys).
    validate_cross_references(&mut ctx);

    ParseOutcome {
        config: ctx.config,
        provenance: ctx.provenance,
        user_bound_keys: ctx.user_bound_keys,
        diagnostics: ctx.diagnostics,
    }
}

struct ParserCtx<'a> {
    config: OmasiumConfig,
    provenance: BTreeMap<String, ValueSource>,
    user_bound_keys: BTreeSet<String>,
    diagnostics: Vec<ConfigDiagnostic>,
    source_text: Option<&'a str>,
    source_file: Option<PathBuf>,
    known_profiles: &'a BTreeSet<String>,
}

impl<'a> ParserCtx<'a> {
    fn find_line(&self, hint: &str) -> Option<u32> {
        let src = self.source_text?;
        let leaf = hint
            .rsplit('.')
            .next()
            .unwrap_or(hint)
            .split('[')
            .next()
            .unwrap_or(hint);
        if leaf.is_empty() {
            return None;
        }
        for (idx, line) in src.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("--") {
                continue;
            }
            if line.contains(leaf) {
                return u32::try_from(idx + 1).ok();
            }
        }
        None
    }

    fn record_lua_source(&mut self, field: &str) {
        let line = self.find_line(field);
        let file = self
            .source_file
            .clone()
            .unwrap_or_else(|| PathBuf::from("<inline>"));
        self.provenance
            .insert(field.to_owned(), ValueSource::LuaFile { file, line });
    }

    fn record_ui_source(&mut self, field: &str, ui_file: Option<&Path>) {
        self.provenance.insert(
            field.to_owned(),
            ValueSource::UiOverride {
                file: ui_file.map(Path::to_path_buf),
            },
        );
    }

    fn error(&mut self, kind: DiagnosticKind, field: &str, message: impl Into<String>) {
        let line = self.find_line(field);
        self.diagnostics.push(ConfigDiagnostic::error(
            kind,
            self.source_file.clone(),
            line,
            Some(field.to_owned()),
            message,
        ));
    }

    fn error_with_hint(
        &mut self,
        kind: DiagnosticKind,
        field: &str,
        line_hint: &str,
        message: impl Into<String>,
    ) {
        let line = self.find_line(line_hint).or_else(|| self.find_line(field));
        self.diagnostics.push(ConfigDiagnostic::error(
            kind,
            self.source_file.clone(),
            line,
            Some(field.to_owned()),
            message,
        ));
    }

    fn warning(&mut self, kind: DiagnosticKind, field: &str, message: impl Into<String>) {
        let line = self.find_line(field);
        self.diagnostics.push(ConfigDiagnostic::warning(
            kind,
            self.source_file.clone(),
            line,
            Some(field.to_owned()),
            message,
        ));
    }

    fn check_unknown_keys(&mut self, table: &LuaTable, prefix: &str, allowed: &[&str]) {
        if table.has_non_string_non_seq_keys || !table.sequence.is_empty() {
            let field = if prefix.is_empty() { "<root>" } else { prefix };
            self.error(
                DiagnosticKind::InvalidType,
                field,
                "expected a string-keyed table without positional array elements",
            );
        }
        for key in table.entries.keys() {
            if !allowed.contains(&key.as_str()) {
                let field = join_path(prefix, key);
                let suggestion = closest_match(key, allowed)
                    .map(|s| format!("; did you mean `{s}`?"))
                    .unwrap_or_default();
                self.error_with_hint(
                    DiagnosticKind::UnknownField,
                    &field,
                    key,
                    format!("unknown configuration field `{key}`{suggestion}"),
                );
            }
        }
    }

    fn expect_table<'v>(&mut self, val: &'v LuaVal, field: &str) -> Option<&'v LuaTable> {
        match val {
            LuaVal::Table(t) => Some(t),
            other => {
                self.error(
                    DiagnosticKind::InvalidType,
                    field,
                    format!("expected table, got {}", other.type_name()),
                );
                None
            }
        }
    }

    fn expect_bool(&mut self, val: &LuaVal, field: &str) -> Option<bool> {
        match val {
            LuaVal::Bool(b) => Some(*b),
            other => {
                self.error(
                    DiagnosticKind::InvalidType,
                    field,
                    format!("expected boolean, got {}", other.type_name()),
                );
                None
            }
        }
    }

    fn expect_string(&mut self, val: &LuaVal, field: &str) -> Option<String> {
        match val {
            LuaVal::String(s) => Some(s.clone()),
            other => {
                self.error(
                    DiagnosticKind::InvalidType,
                    field,
                    format!("expected string, got {}", other.type_name()),
                );
                None
            }
        }
    }

    fn expect_u64(&mut self, val: &LuaVal, field: &str) -> Option<u64> {
        match val {
            LuaVal::Integer(i) if *i >= 0 => Some(*i as u64),
            LuaVal::Integer(i) => {
                self.error(
                    DiagnosticKind::InvalidValue,
                    field,
                    format!("expected non-negative integer, got {i}"),
                );
                None
            }
            other => {
                self.error(
                    DiagnosticKind::InvalidType,
                    field,
                    format!("expected non-negative integer, got {}", other.type_name()),
                );
                None
            }
        }
    }

    fn expect_u32(&mut self, val: &LuaVal, field: &str) -> Option<u32> {
        let v = self.expect_u64(val, field)?;
        match u32::try_from(v) {
            Ok(n) => Some(n),
            Err(_) => {
                self.error(
                    DiagnosticKind::InvalidValue,
                    field,
                    format!("integer {v} exceeds u32 range"),
                );
                None
            }
        }
    }

    fn expect_f64(&mut self, val: &LuaVal, field: &str) -> Option<f64> {
        match val {
            LuaVal::Number(n) if n.is_finite() => Some(*n),
            LuaVal::Integer(i) => Some(*i as f64),
            other => {
                self.error(
                    DiagnosticKind::InvalidType,
                    field,
                    format!("expected finite number, got {}", other.type_name()),
                );
                None
            }
        }
    }

    fn expect_optional_sec_timer(&mut self, val: &LuaVal, field: &str) -> Option<Option<u64>> {
        match val {
            LuaVal::Bool(false) => Some(None),
            LuaVal::Bool(true) => {
                self.error(
                    DiagnosticKind::InvalidValue,
                    field,
                    "use a positive number of seconds or `false` to disable this timer",
                );
                None
            }
            LuaVal::Integer(i) if *i > 0 => Some(Some(*i as u64)),
            LuaVal::Integer(i) => {
                self.error(
                    DiagnosticKind::InvalidValue,
                    field,
                    format!("timer seconds must be positive or `false`, got {i}"),
                );
                None
            }
            other => {
                self.error(
                    DiagnosticKind::InvalidType,
                    field,
                    format!(
                        "expected positive integer seconds or `false`, got {}",
                        other.type_name()
                    ),
                );
                None
            }
        }
    }

    fn expect_string_list(&mut self, val: &LuaVal, field: &str) -> Option<Vec<String>> {
        let tbl = self.expect_table(val, field)?;
        if !tbl.is_pure_sequence() {
            self.error(
                DiagnosticKind::InvalidType,
                field,
                "expected array (list) of strings",
            );
            return None;
        }
        let mut out = Vec::with_capacity(tbl.sequence.len());
        for (idx, item) in tbl.sequence.iter().enumerate() {
            let item_field = format!("{field}[{}]", idx + 1);
            if let Some(s) = self.expect_string(item, &item_field) {
                out.push(s);
            }
        }
        Some(out)
    }

    fn expect_u32_pair(&mut self, val: &LuaVal, field: &str) -> Option<[u32; 2]> {
        let tbl = self.expect_table(val, field)?;
        if !tbl.is_pure_sequence() || tbl.sequence.len() != 2 {
            self.error(
                DiagnosticKind::InvalidValue,
                field,
                "expected a 2-element array `{ width, height }`",
            );
            return None;
        }
        let w = self.expect_u32(&tbl.sequence[0], &format!("{field}[1]"))?;
        let h = self.expect_u32(&tbl.sequence[1], &format!("{field}[2]"))?;
        Some([w, h])
    }
}

fn join_path(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

// ---------------------------------------------------------------------------
// UI Overrides Layer (`Default` < `UiOverride` < `LuaFile`)
// ---------------------------------------------------------------------------

fn apply_ui_overrides(
    ctx: &mut ParserCtx<'_>,
    overrides: &BTreeMap<String, serde_json::Value>,
    ui_file: Option<&Path>,
) {
    for (field, val) in overrides {
        let applied = match field.as_str() {
            "reader.auto_tuned" => val.as_bool().map(|b| ctx.config.reader.auto_tuned = b),
            "styler.auto_tuned" => val.as_bool().map(|b| ctx.config.styler.auto_tuned = b),
            key if key.starts_with("sites.") => val.as_bool().and_then(|b| {
                let (host, feature) = key
                    .strip_prefix("sites.")?
                    .strip_suffix(".auto")?
                    .rsplit_once('.')?;
                if host.is_empty() {
                    return None;
                }
                let site = ctx.config.sites.entry(host.to_owned()).or_default();
                match feature {
                    "reader" => site.reader.get_or_insert_default().auto = Some(b),
                    "styler" => site.styler.get_or_insert_default().auto = Some(b),
                    _ => return None,
                }
                Some(())
            }),
            "appearance.theme" => val.as_str().map(|s| {
                ctx.config.appearance.theme = s.to_owned();
            }),
            "appearance.rail.visible" | "rail.visible" => val.as_bool().map(|b| {
                ctx.config.appearance.rail.visible = b;
                ctx.config.rail.visible = b;
            }),
            "rail.numbers" => val.as_str().and_then(|s| match s {
                "hold_ctrl" => {
                    ctx.config.rail.numbers = RailNumbersMode::HoldCtrl;
                    ctx.config.appearance.rail.numbers = RailNumbersMode::HoldCtrl;
                    Some(())
                }
                "always" => {
                    ctx.config.rail.numbers = RailNumbersMode::Always;
                    ctx.config.appearance.rail.numbers = RailNumbersMode::Always;
                    Some(())
                }
                "never" => {
                    ctx.config.rail.numbers = RailNumbersMode::Never;
                    ctx.config.appearance.rail.numbers = RailNumbersMode::Never;
                    Some(())
                }
                _ => None,
            }),
            "rail.show_cold_dim" => val.as_bool().map(|b| {
                ctx.config.rail.show_cold_dim = b;
            }),
            "rail.hover_preview" => val.as_bool().map(|b| {
                ctx.config.rail.hover_preview = b;
            }),
            "chrome.topbar" => val.as_str().and_then(|s| match s {
                "always" => {
                    ctx.config.chrome.topbar = TopbarMode::Always;
                    Some(())
                }
                "auto" => {
                    ctx.config.chrome.topbar = TopbarMode::Auto;
                    Some(())
                }
                _ => None,
            }),
            "panel.dock" => val.as_str().and_then(|s| match s {
                "auto" => {
                    ctx.config.panel.dock = PanelDockMode::Auto;
                    Some(())
                }
                "overlay" => {
                    ctx.config.panel.dock = PanelDockMode::Overlay;
                    Some(())
                }
                _ => None,
            }),
            "panel.width" => val.as_u64().and_then(|w| {
                if (280..=520).contains(&w) {
                    ctx.config.panel.width = w as u32;
                    Some(())
                } else {
                    None
                }
            }),
            "browsing.default_profile" => val.as_str().map(|s| {
                ctx.config.browsing.default_profile = s.to_owned();
            }),
            "browsing.restore_tabs" => val.as_bool().map(|b| {
                ctx.config.browsing.restore_tabs = b;
            }),
            "browsing.search_url" => val.as_str().map(|s| {
                ctx.config.browsing.search_url = s.to_owned();
            }),
            "reader.default_mode" => val.as_str().and_then(|s| match s {
                "article" => {
                    ctx.config.reader.default_mode = ReaderDefaultMode::Article;
                    Some(())
                }
                "full" => {
                    ctx.config.reader.default_mode = ReaderDefaultMode::Full;
                    Some(())
                }
                _ => None,
            }),
            "reader.font_size" => val.as_u64().and_then(|n| {
                if (10..=48).contains(&n) {
                    ctx.config.reader.font_size = n as u32;
                    Some(())
                } else {
                    None
                }
            }),
            "reader.measure" => val.as_str().and_then(|s| {
                validate_reader_measure(s).ok()?;
                ctx.config.reader.measure = s.to_owned();
                Some(())
            }),
            "reader.font_family" | "styler.font_family" => val
                .as_str()
                .and_then(ReaderFontFamily::parse)
                .map(|family| {
                    if field == "reader.font_family" {
                        ctx.config.reader.font_family = family;
                    } else {
                        ctx.config.styler.font_family = family;
                    }
                }),
            "reader.copy_format" => val.as_str().and_then(|s| match s {
                "source_header" => {
                    ctx.config.reader.copy_format = ReaderCopyFormat::SourceHeader;
                    Some(())
                }
                "frontmatter" => {
                    ctx.config.reader.copy_format = ReaderCopyFormat::Frontmatter;
                    Some(())
                }
                "body" => {
                    ctx.config.reader.copy_format = ReaderCopyFormat::Body;
                    Some(())
                }
                _ => None,
            }),
            "shield.mode" => val.as_str().and_then(|s| match s {
                "off" => {
                    ctx.config.shield.mode = ShieldMode::Off;
                    Some(())
                }
                "standard" => {
                    ctx.config.shield.mode = ShieldMode::Standard;
                    Some(())
                }
                "strict" => {
                    ctx.config.shield.mode = ShieldMode::Strict;
                    Some(())
                }
                _ => None,
            }),
            "vault.backend" => val.as_str().and_then(|s| match s {
                "off" => {
                    ctx.config.vault.backend = VaultBackend::Off;
                    Some(())
                }
                "1password" => {
                    ctx.config.vault.backend = VaultBackend::OnePassword;
                    Some(())
                }
                "bitwarden" => {
                    ctx.config.vault.backend = VaultBackend::Bitwarden;
                    Some(())
                }
                "keepassxc" => {
                    ctx.config.vault.backend = VaultBackend::KeePassXc;
                    Some(())
                }
                "pass" => {
                    ctx.config.vault.backend = VaultBackend::Pass;
                    Some(())
                }
                "gopass" => {
                    ctx.config.vault.backend = VaultBackend::Gopass;
                    Some(())
                }
                _ => None,
            }),
            "media.mpris" => val.as_bool().map(|b| {
                ctx.config.media.mpris = b;
            }),
            "media.autoplay" => val.as_str().and_then(|s| match s {
                "allow" => {
                    ctx.config.media.autoplay = AutoplayPolicy::Allow;
                    Some(())
                }
                "block_audible" => {
                    ctx.config.media.autoplay = AutoplayPolicy::BlockAudible;
                    Some(())
                }
                "block_all" => {
                    ctx.config.media.autoplay = AutoplayPolicy::BlockAll;
                    Some(())
                }
                _ => None,
            }),
            "memory.lazy_session_restore" => val.as_bool().map(|b| {
                ctx.config.memory.lazy_session_restore = b;
            }),
            "memory.psi_reclaim" => val.as_bool().map(|b| {
                ctx.config.memory.psi_reclaim = b;
            }),
            "memory.zram_proactive_reclaim" => val.as_bool().map(|b| {
                ctx.config.memory.zram_proactive_reclaim = b;
            }),
            "memory.max_live_tabs" => val.as_u64().and_then(|n| {
                if (2..=64).contains(&n) {
                    ctx.config.memory.max_live_tabs = n as usize;
                    Some(())
                } else {
                    None
                }
            }),
            "sync.mode" => val.as_str().and_then(|s| match s {
                "off" => {
                    ctx.config.sync.mode = SyncMode::Off;
                    Some(())
                }
                "folder" => {
                    ctx.config.sync.mode = SyncMode::Folder;
                    Some(())
                }
                _ => None,
            }),
            "automation.default_access" => val.as_str().and_then(|s| match s {
                "ask" => {
                    ctx.config.automation.default_access = AutomationDefaultAccess::Ask;
                    Some(())
                }
                "deny" => {
                    ctx.config.automation.default_access = AutomationDefaultAccess::Deny;
                    Some(())
                }
                _ => None,
            }),
            "downloads.dir" => val.as_str().map(|s| {
                ctx.config.downloads.dir = s.to_owned();
            }),
            "downloads.ask_where" => val.as_bool().map(|b| {
                ctx.config.downloads.ask_where = b;
            }),
            "downloads.write_origin_xattr" => val.as_bool().map(|b| {
                ctx.config.downloads.write_origin_xattr = b;
            }),
            "history.days" => val.as_u64().and_then(|d| {
                u32::try_from(d).ok().map(|days| {
                    ctx.config.history.days = days;
                })
            }),
            _ => None,
        };
        if applied.is_some() {
            ctx.record_ui_source(field, ui_file);
        }
    }
}

// ---------------------------------------------------------------------------
// Root Table Parsing
// ---------------------------------------------------------------------------

const ROOT_FIELDS: &[&str] = &[
    "version",
    "appearance",
    "rail",
    "chrome",
    "panel",
    "agent",
    "notes",
    "browsing",
    "workspaces",
    "commands",
    "keys",
    "global_keys",
    "sites",
    "windows",
    "splits",
    "organization",
    "cleanup",
    "memory",
    "reader",
    "styler",
    "reading_list",
    "sync",
    "shield",
    "extensions",
    "vault",
    "passkeys",
    "peek",
    "external_links",
    "routing",
    "downloads",
    "media",
    "pip",
    "history",
    "automation",
    "lenses",
];

fn parse_root_table(ctx: &mut ParserCtx<'_>, root: &LuaTable) {
    ctx.check_unknown_keys(root, "", ROOT_FIELDS);

    if let Some(v) = root.entries.get("version")
        && let Some(ver) = ctx.expect_u32(v, "version")
    {
        if ver != SUPPORTED_CONFIG_VERSION {
            ctx.error(
                DiagnosticKind::UnsupportedVersion,
                "version",
                format!(
                    "unsupported configuration schema version {ver}; expected {SUPPORTED_CONFIG_VERSION}"
                ),
            );
        } else {
            ctx.config.version = ver;
            ctx.record_lua_source("version");
        }
    }

    if let Some(v) = root.entries.get("appearance")
        && let Some(t) = ctx.expect_table(v, "appearance")
    {
        parse_appearance(ctx, t);
    }

    if let Some(v) = root.entries.get("rail")
        && let Some(t) = ctx.expect_table(v, "rail")
    {
        parse_rail(ctx, t, "rail");
    }

    if let Some(v) = root.entries.get("chrome")
        && let Some(t) = ctx.expect_table(v, "chrome")
    {
        parse_chrome(ctx, t);
    }

    if let Some(v) = root.entries.get("panel")
        && let Some(t) = ctx.expect_table(v, "panel")
    {
        parse_panel(ctx, t);
    }

    if let Some(v) = root.entries.get("agent")
        && let Some(t) = ctx.expect_table(v, "agent")
    {
        parse_agent(ctx, t);
    }

    if let Some(v) = root.entries.get("notes")
        && let Some(t) = ctx.expect_table(v, "notes")
    {
        parse_notes(ctx, t);
    }

    if let Some(v) = root.entries.get("browsing")
        && let Some(t) = ctx.expect_table(v, "browsing")
    {
        parse_browsing(ctx, t);
    }

    // Parse commands BEFORE keys and global_keys so `user.<name>` actions are known.
    if let Some(v) = root.entries.get("commands")
        && let Some(t) = ctx.expect_table(v, "commands")
    {
        parse_commands(ctx, t);
    }

    if let Some(v) = root.entries.get("workspaces") {
        parse_workspaces(ctx, v);
    }

    if let Some(v) = root.entries.get("keys")
        && let Some(t) = ctx.expect_table(v, "keys")
    {
        parse_keys(ctx, t);
    }

    if let Some(v) = root.entries.get("global_keys")
        && let Some(t) = ctx.expect_table(v, "global_keys")
    {
        parse_global_keys(ctx, t);
    }

    if let Some(v) = root.entries.get("sites")
        && let Some(t) = ctx.expect_table(v, "sites")
    {
        parse_sites(ctx, t);
    }

    if let Some(v) = root.entries.get("windows")
        && let Some(t) = ctx.expect_table(v, "windows")
    {
        parse_windows(ctx, t);
    }

    if let Some(v) = root.entries.get("splits")
        && let Some(t) = ctx.expect_table(v, "splits")
    {
        parse_splits(ctx, t);
    }

    if let Some(v) = root.entries.get("organization")
        && let Some(t) = ctx.expect_table(v, "organization")
    {
        parse_organization(ctx, t);
    }

    if let Some(v) = root.entries.get("cleanup")
        && let Some(t) = ctx.expect_table(v, "cleanup")
    {
        let cleanup = parse_cleanup(ctx, t, "cleanup");
        ctx.config.cleanup = cleanup.clone();
        ctx.config.organization.cleanup = cleanup;
    }

    if let Some(v) = root.entries.get("memory")
        && let Some(t) = ctx.expect_table(v, "memory")
    {
        parse_memory(ctx, t);
    }

    if let Some(v) = root.entries.get("styler")
        && let Some(t) = ctx.expect_table(v, "styler")
    {
        ctx.check_unknown_keys(t, "styler", &["auto_tuned", "font_family"]);
        if let Some(family) = parse_font_family(ctx, t, "styler.font_family") {
            ctx.config.styler.font_family = family;
        }
        if let Some(v) = t.entries.get("auto_tuned")
            && let Some(b) = ctx.expect_bool(v, "styler.auto_tuned")
        {
            ctx.config.styler.auto_tuned = b;
            ctx.record_lua_source("styler.auto_tuned");
        }
    }
    if let Some(v) = root.entries.get("reader")
        && let Some(t) = ctx.expect_table(v, "reader")
    {
        parse_reader(ctx, t);
    }

    if let Some(v) = root.entries.get("reading_list")
        && let Some(t) = ctx.expect_table(v, "reading_list")
    {
        parse_reading_list(ctx, t);
    }

    if let Some(v) = root.entries.get("sync")
        && let Some(t) = ctx.expect_table(v, "sync")
    {
        parse_sync(ctx, t);
    }

    if let Some(v) = root.entries.get("shield")
        && let Some(t) = ctx.expect_table(v, "shield")
    {
        parse_shield(ctx, t);
    }

    if let Some(v) = root.entries.get("extensions")
        && let Some(t) = ctx.expect_table(v, "extensions")
    {
        parse_extensions(ctx, t);
    }

    if let Some(v) = root.entries.get("vault")
        && let Some(t) = ctx.expect_table(v, "vault")
    {
        parse_vault(ctx, t);
    }

    if let Some(v) = root.entries.get("passkeys")
        && let Some(t) = ctx.expect_table(v, "passkeys")
    {
        parse_passkeys(ctx, t);
    }

    if let Some(v) = root.entries.get("peek")
        && let Some(t) = ctx.expect_table(v, "peek")
    {
        parse_peek(ctx, t);
    }

    if let Some(v) = root.entries.get("external_links")
        && let Some(t) = ctx.expect_table(v, "external_links")
    {
        parse_external_links(ctx, t);
    }

    if let Some(v) = root.entries.get("routing")
        && let Some(t) = ctx.expect_table(v, "routing")
    {
        parse_routing(ctx, t);
    }

    if let Some(v) = root.entries.get("downloads")
        && let Some(t) = ctx.expect_table(v, "downloads")
    {
        parse_downloads(ctx, t);
    }

    if let Some(v) = root.entries.get("media")
        && let Some(t) = ctx.expect_table(v, "media")
    {
        parse_media(ctx, t);
    }

    if let Some(v) = root.entries.get("pip")
        && let Some(t) = ctx.expect_table(v, "pip")
    {
        parse_pip(ctx, t);
    }

    if let Some(v) = root.entries.get("history")
        && let Some(t) = ctx.expect_table(v, "history")
    {
        parse_history(ctx, t);
    }

    if let Some(v) = root.entries.get("automation")
        && let Some(t) = ctx.expect_table(v, "automation")
    {
        parse_automation(ctx, t);
    }

    if let Some(v) = root.entries.get("lenses")
        && let Some(t) = ctx.expect_table(v, "lenses")
    {
        parse_lenses(ctx, t);
    }
}

// ---------------------------------------------------------------------------
// Section Parsers
// ---------------------------------------------------------------------------

fn parse_appearance(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "appearance", &["theme", "rail", "tab_details"]);

    if let Some(v) = t.entries.get("theme")
        && let Some(s) = ctx.expect_string(v, "appearance.theme")
    {
        if s.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "appearance.theme",
                "theme name cannot be empty",
            );
        } else {
            ctx.config.appearance.theme = s;
            ctx.record_lua_source("appearance.theme");
        }
    }

    if let Some(v) = t.entries.get("rail")
        && let Some(rt) = ctx.expect_table(v, "appearance.rail")
    {
        parse_rail(ctx, rt, "appearance.rail");
    }

    if let Some(v) = t.entries.get("tab_details")
        && let Some(s) = ctx.expect_string(v, "appearance.tab_details")
    {
        match s.as_str() {
            "closed" => {
                ctx.config.appearance.tab_details = TabDetailsMode::Closed;
                ctx.record_lua_source("appearance.tab_details");
            }
            "open" => {
                ctx.config.appearance.tab_details = TabDetailsMode::Open;
                ctx.record_lua_source("appearance.tab_details");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "appearance.tab_details",
                format!("expected `closed` or `open`, got `{s}`"),
            ),
        }
    }
}

fn parse_rail(ctx: &mut ParserCtx<'_>, t: &LuaTable, prefix: &str) {
    ctx.check_unknown_keys(
        t,
        prefix,
        &[
            "visible",
            "numbers",
            "global_pins_max",
            "show_cold_dim",
            "hover_preview",
            "hover_delay_ms",
            "nest_opened_tabs",
        ],
    );

    if let Some(v) = t.entries.get("visible")
        && let Some(b) = ctx.expect_bool(v, &join_path(prefix, "visible"))
    {
        ctx.config.appearance.rail.visible = b;
        ctx.config.rail.visible = b;
        ctx.record_lua_source(&join_path(prefix, "visible"));
    }

    if let Some(v) = t.entries.get("numbers") {
        let field = join_path(prefix, "numbers");
        if let Some(s) = ctx.expect_string(v, &field) {
            match s.as_str() {
                "hold_ctrl" => {
                    ctx.config.appearance.rail.numbers = RailNumbersMode::HoldCtrl;
                    ctx.config.rail.numbers = RailNumbersMode::HoldCtrl;
                    ctx.record_lua_source(&field);
                }
                "always" => {
                    ctx.config.appearance.rail.numbers = RailNumbersMode::Always;
                    ctx.config.rail.numbers = RailNumbersMode::Always;
                    ctx.record_lua_source(&field);
                }
                "never" => {
                    ctx.config.appearance.rail.numbers = RailNumbersMode::Never;
                    ctx.config.rail.numbers = RailNumbersMode::Never;
                    ctx.record_lua_source(&field);
                }
                _ => ctx.error(
                    DiagnosticKind::InvalidValue,
                    &field,
                    format!("expected `hold_ctrl`, `always`, or `never`, got `{s}`"),
                ),
            }
        }
    }

    if let Some(v) = t.entries.get("global_pins_max") {
        let field = join_path(prefix, "global_pins_max");
        if let Some(n) = ctx.expect_u64(v, &field) {
            if n > 12 {
                ctx.error(
                    DiagnosticKind::InvalidValue,
                    &field,
                    format!("global_pins_max {n} exceeds supported cap 12"),
                );
            } else {
                ctx.config.rail.global_pins_max = n as usize;
                ctx.config.organization.global_pins_max = n as usize;
                ctx.record_lua_source(&field);
            }
        }
    }

    if let Some(v) = t.entries.get("show_cold_dim") {
        let field = join_path(prefix, "show_cold_dim");
        if let Some(b) = ctx.expect_bool(v, &field) {
            ctx.config.rail.show_cold_dim = b;
            ctx.record_lua_source(&field);
        }
    }

    if let Some(v) = t.entries.get("hover_preview") {
        let field = join_path(prefix, "hover_preview");
        if let Some(b) = ctx.expect_bool(v, &field) {
            ctx.config.rail.hover_preview = b;
            ctx.record_lua_source(&field);
        }
    }

    if let Some(v) = t.entries.get("hover_delay_ms") {
        let field = join_path(prefix, "hover_delay_ms");
        if let Some(ms) = ctx.expect_u64(v, &field) {
            ctx.config.rail.hover_delay_ms = ms;
            ctx.record_lua_source(&field);
        }
    }

    if let Some(v) = t.entries.get("nest_opened_tabs") {
        let field = join_path(prefix, "nest_opened_tabs");
        if let Some(b) = ctx.expect_bool(v, &field) {
            ctx.config.rail.nest_opened_tabs = b;
            ctx.record_lua_source(&field);
        }
    }
}

fn parse_chrome(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "chrome", &["topbar"]);
    if let Some(v) = t.entries.get("topbar")
        && let Some(s) = ctx.expect_string(v, "chrome.topbar")
    {
        match s.as_str() {
            "always" => {
                ctx.config.chrome.topbar = TopbarMode::Always;
                ctx.record_lua_source("chrome.topbar");
            }
            "auto" => {
                ctx.config.chrome.topbar = TopbarMode::Auto;
                ctx.record_lua_source("chrome.topbar");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "chrome.topbar",
                format!("expected `always` or `auto`, got `{s}`"),
            ),
        }
    }
}

fn parse_panel(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "panel", &["tabs", "dock", "width"]);

    if let Some(v) = t.entries.get("tabs")
        && let Some(items) = ctx.expect_string_list(v, "panel.tabs")
    {
        let mut parsed = Vec::with_capacity(items.len());
        let mut seen = HashSet::new();
        let mut ok = true;
        for (idx, item) in items.iter().enumerate() {
            let field = format!("panel.tabs[{}]", idx + 1);
            let tab = match item.as_str() {
                "about" => Some(PanelTab::About),
                "note" => Some(PanelTab::Note),
                "read" => Some(PanelTab::Read),
                "saved" => Some(PanelTab::Saved),
                "agent" => Some(PanelTab::Agent),
                other => {
                    ctx.error(
                        DiagnosticKind::InvalidValue,
                        &field,
                        format!(
                            "unknown right panel tab `{other}`; expected one of about, note, read, saved, agent"
                        ),
                    );
                    ok = false;
                    None
                }
            };
            if let Some(tab) = tab {
                if !seen.insert(tab) {
                    ctx.error(
                        DiagnosticKind::InvalidValue,
                        &field,
                        format!("duplicate panel tab `{item}`"),
                    );
                    ok = false;
                } else {
                    parsed.push(tab);
                }
            }
        }
        if parsed.is_empty() && ok {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "panel.tabs",
                "panel.tabs cannot be empty",
            );
        } else if ok {
            ctx.config.panel.tabs = parsed;
            ctx.record_lua_source("panel.tabs");
        }
    }

    if let Some(v) = t.entries.get("dock")
        && let Some(s) = ctx.expect_string(v, "panel.dock")
    {
        match s.as_str() {
            "auto" => {
                ctx.config.panel.dock = PanelDockMode::Auto;
                ctx.record_lua_source("panel.dock");
            }
            "overlay" => {
                ctx.config.panel.dock = PanelDockMode::Overlay;
                ctx.record_lua_source("panel.dock");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "panel.dock",
                format!("expected `auto` or `overlay`, got `{s}`"),
            ),
        }
    }

    if let Some(v) = t.entries.get("width")
        && let Some(w) = ctx.expect_u32(v, "panel.width")
    {
        if !(280..=520).contains(&w) {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "panel.width",
                format!("panel.width {w} must be within 280..=520 px"),
            );
        } else {
            ctx.config.panel.width = w;
            ctx.record_lua_source("panel.width");
        }
    }
}

fn parse_agent(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "agent", &["command", "fallback_dir"]);
    if let Some(v) = t.entries.get("command")
        && let Some(s) = ctx.expect_string(v, "agent.command")
    {
        if s.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "agent.command",
                "agent.command cannot be empty",
            );
        } else {
            ctx.config.agent.command = s;
            ctx.record_lua_source("agent.command");
        }
    }
    if let Some(v) = t.entries.get("fallback_dir")
        && let Some(s) = ctx.expect_string(v, "agent.fallback_dir")
    {
        if s.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "agent.fallback_dir",
                "agent.fallback_dir cannot be empty",
            );
        } else {
            ctx.config.agent.fallback_dir = s;
            ctx.record_lua_source("agent.fallback_dir");
        }
    }
}

fn parse_notes(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "notes", &["dir"]);
    if let Some(v) = t.entries.get("dir")
        && let Some(s) = ctx.expect_string(v, "notes.dir")
    {
        if s.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "notes.dir",
                "notes.dir cannot be empty",
            );
        } else {
            ctx.config.notes.dir = s;
            ctx.record_lua_source("notes.dir");
        }
    }
}

fn parse_browsing(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "browsing",
        &["default_profile", "restore_tabs", "search_url"],
    );

    if let Some(v) = t.entries.get("default_profile")
        && let Some(s) = ctx.expect_string(v, "browsing.default_profile")
    {
        if s.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "browsing.default_profile",
                "browsing.default_profile cannot be empty",
            );
        } else {
            ctx.config.browsing.default_profile = s;
            ctx.record_lua_source("browsing.default_profile");
        }
    }

    if let Some(v) = t.entries.get("restore_tabs")
        && let Some(b) = ctx.expect_bool(v, "browsing.restore_tabs")
    {
        ctx.config.browsing.restore_tabs = b;
        ctx.record_lua_source("browsing.restore_tabs");
    }

    if let Some(v) = t.entries.get("search_url")
        && let Some(s) = ctx.expect_string(v, "browsing.search_url")
    {
        if !(s.starts_with("https://") || s.starts_with("http://")) || !s.contains("{query}") {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "browsing.search_url",
                "browsing.search_url must be an http(s) URL containing `{query}`",
            );
        } else {
            ctx.config.browsing.search_url = s;
            ctx.record_lua_source("browsing.search_url");
        }
    }
}

fn parse_workspaces(ctx: &mut ParserCtx<'_>, val: &LuaVal) {
    let Some(tbl) = ctx.expect_table(val, "workspaces") else {
        return;
    };
    if !tbl.is_pure_sequence() {
        ctx.error(
            DiagnosticKind::InvalidType,
            "workspaces",
            "workspaces must be an array (list) of workspace tables",
        );
        return;
    }

    let mut parsed = Vec::with_capacity(tbl.sequence.len());
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut seen_desktop: HashMap<(String, u32), String> = HashMap::new();

    for (idx, item) in tbl.sequence.iter().enumerate() {
        let prefix = format!("workspaces[{}]", idx + 1);
        let Some(wt) = ctx.expect_table(item, &prefix) else {
            continue;
        };
        ctx.check_unknown_keys(
            wt,
            &prefix,
            &["name", "profile", "project", "desktop", "pins", "cleanup"],
        );

        let name = match wt.entries.get("name") {
            Some(v) => ctx.expect_string(v, &format!("{prefix}.name")),
            None => {
                ctx.error(
                    DiagnosticKind::InvalidValue,
                    &format!("{prefix}.name"),
                    "workspace entry requires a non-empty `name`",
                );
                None
            }
        };

        let Some(name) = name else {
            continue;
        };
        if name.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                &format!("{prefix}.name"),
                "workspace `name` cannot be empty",
            );
            continue;
        }
        if !seen_names.insert(name.clone()) {
            ctx.error_with_hint(
                DiagnosticKind::DuplicateWorkspace,
                &format!("{prefix}.name"),
                &name,
                format!("duplicate workspace name `{name}`"),
            );
            continue;
        }

        let profile = match wt.entries.get("profile") {
            Some(v) => ctx.expect_string(v, &format!("{prefix}.profile")),
            None => None,
        };

        let project = if let Some(v) = wt.entries.get("project") {
            if let Some(pt) = ctx.expect_table(v, &format!("{prefix}.project")) {
                ctx.check_unknown_keys(
                    pt,
                    &format!("{prefix}.project"),
                    &["repo", "t3", "dev_machine"],
                );
                let repo = pt
                    .entries
                    .get("repo")
                    .and_then(|x| ctx.expect_string(x, &format!("{prefix}.project.repo")));
                let t3 = pt
                    .entries
                    .get("t3")
                    .and_then(|x| ctx.expect_string(x, &format!("{prefix}.project.t3")));
                let dev_machine = pt
                    .entries
                    .get("dev_machine")
                    .and_then(|x| ctx.expect_string(x, &format!("{prefix}.project.dev_machine")));
                Some(WorkspaceProjectConfig {
                    repo,
                    t3,
                    dev_machine,
                })
            } else {
                None
            }
        } else {
            None
        };

        let desktop = if let Some(v) = wt.entries.get("desktop") {
            if let Some(dt) = ctx.expect_table(v, &format!("{prefix}.desktop")) {
                ctx.check_unknown_keys(dt, &format!("{prefix}.desktop"), &["display", "slot"]);
                let display = dt
                    .entries
                    .get("display")
                    .and_then(|x| ctx.expect_string(x, &format!("{prefix}.desktop.display")));
                let slot = dt
                    .entries
                    .get("slot")
                    .and_then(|x| ctx.expect_u32(x, &format!("{prefix}.desktop.slot")));
                if let Some(s) = slot
                    && s == 0
                {
                    ctx.error(
                        DiagnosticKind::InvalidValue,
                        &format!("{prefix}.desktop.slot"),
                        "desktop workspace slot must be >= 1",
                    );
                }
                if let (Some(disp), Some(sl)) = (&display, slot)
                    && let Some(prev) = seen_desktop.insert((disp.clone(), sl), name.clone())
                {
                    ctx.error(
                        DiagnosticKind::DuplicateDesktopMapping,
                        &format!("{prefix}.desktop"),
                        format!(
                            "desktop mapping ({disp}, slot {sl}) duplicates workspace `{prev}`"
                        ),
                    );
                }
                Some(WorkspaceDesktopConfig { display, slot })
            } else {
                None
            }
        } else {
            None
        };

        let mut pins = Vec::new();
        if let Some(v) = wt.entries.get("pins")
            && let Some(pins_tbl) = ctx.expect_table(v, &format!("{prefix}.pins"))
        {
            if !pins_tbl.is_pure_sequence() {
                ctx.error(
                    DiagnosticKind::InvalidType,
                    &format!("{prefix}.pins"),
                    "workspace `pins` must be a list of `{ title, url }` tables",
                );
            } else {
                for (pidx, pval) in pins_tbl.sequence.iter().enumerate() {
                    let pfield = format!("{prefix}.pins[{}]", pidx + 1);
                    if let Some(pt) = ctx.expect_table(pval, &pfield) {
                        ctx.check_unknown_keys(pt, &pfield, &["title", "url"]);
                        let title = match pt.entries.get("title") {
                            Some(x) => ctx.expect_string(x, &format!("{pfield}.title")),
                            None => {
                                ctx.error(
                                    DiagnosticKind::InvalidValue,
                                    &format!("{pfield}.title"),
                                    "pin entry requires `title`",
                                );
                                None
                            }
                        };
                        let url = match pt.entries.get("url") {
                            Some(x) => ctx.expect_string(x, &format!("{pfield}.url")),
                            None => {
                                ctx.error(
                                    DiagnosticKind::InvalidValue,
                                    &format!("{pfield}.url"),
                                    "pin entry requires `url`",
                                );
                                None
                            }
                        };
                        if let (Some(title), Some(url)) = (title, url) {
                            if title.trim().is_empty() || url.trim().is_empty() {
                                ctx.error(
                                    DiagnosticKind::InvalidValue,
                                    &pfield,
                                    "pin `title` and `url` cannot be empty",
                                );
                            } else {
                                pins.push(WorkspacePinConfig { title, url });
                            }
                        }
                    }
                }
            }
        }

        let cleanup = if let Some(v) = wt.entries.get("cleanup") {
            ctx.expect_table(v, &format!("{prefix}.cleanup"))
                .map(|ct| parse_cleanup(ctx, ct, &format!("{prefix}.cleanup")))
        } else {
            None
        };

        parsed.push(WorkspaceConfig {
            name,
            profile,
            project,
            desktop,
            pins,
            cleanup,
        });
    }

    ctx.config.workspaces = parsed;
    ctx.record_lua_source("workspaces");
}

fn parse_commands(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    if !t.is_pure_map() {
        ctx.error(
            DiagnosticKind::InvalidType,
            "commands",
            "commands must be a table mapping command names to command definitions",
        );
        return;
    }

    let mut parsed = BTreeMap::new();
    for (name, val) in &t.entries {
        let field = format!("commands.{name}");
        if !is_valid_user_command_name(name) {
            ctx.error_with_hint(
                DiagnosticKind::InvalidValue,
                &field,
                name,
                format!(
                    "invalid command name `{name}`; use lowercase alphanumeric/underscore/hyphen without `user.` prefix"
                ),
            );
            continue;
        }
        let Some(ct) = ctx.expect_table(val, &field) else {
            continue;
        };
        ctx.check_unknown_keys(ct, &field, &["title", "action", "args", "workflow"]);

        let title = match ct.entries.get("title") {
            Some(v) => ctx.expect_string(v, &format!("{field}.title")),
            None => {
                ctx.error(
                    DiagnosticKind::InvalidValue,
                    &format!("{field}.title"),
                    "user command requires a non-empty `title`",
                );
                None
            }
        };

        let action = ct
            .entries
            .get("action")
            .and_then(|v| ctx.expect_string(v, &format!("{field}.action")));

        let workflow = ct
            .entries
            .get("workflow")
            .and_then(|v| ctx.expect_string(v, &format!("{field}.workflow")));

        let mut args = BTreeMap::new();
        if let Some(v) = ct.entries.get("args")
            && let Some(at) = ctx.expect_table(v, &format!("{field}.args"))
        {
            if !at.is_pure_map() {
                ctx.error(
                    DiagnosticKind::InvalidType,
                    &format!("{field}.args"),
                    "command `args` must be a key-value table",
                );
            } else {
                for (ak, av) in &at.entries {
                    match av.to_json() {
                        Ok(jv) => {
                            args.insert(ak.clone(), jv);
                        }
                        Err(err) => ctx.error(
                            DiagnosticKind::InvalidValue,
                            &format!("{field}.args.{ak}"),
                            err,
                        ),
                    }
                }
            }
        }

        match (&action, &workflow) {
            (Some(_), Some(_)) => {
                ctx.error(
                    DiagnosticKind::InvalidValue,
                    &field,
                    "user command must specify either `action` or `workflow`, not both",
                );
                continue;
            }
            (None, None) => {
                ctx.error(
                    DiagnosticKind::InvalidValue,
                    &field,
                    "user command must specify either `action` or `workflow`",
                );
                continue;
            }
            (Some(act), None) => {
                if !is_builtin_action(act) {
                    ctx.error_with_hint(
                        DiagnosticKind::UnknownAction,
                        &format!("{field}.action"),
                        act,
                        format!("unknown built-in action `{act}` in command `user.{name}`"),
                    );
                    continue;
                }
            }
            (None, Some(wf)) => {
                if !args.is_empty() {
                    ctx.error(
                        DiagnosticKind::InvalidValue,
                        &format!("{field}.args"),
                        "workflow commands cannot also specify `args`",
                    );
                    continue;
                }
                if !is_safe_relative_workflow_path(wf) {
                    ctx.error_with_hint(
                        DiagnosticKind::SandboxViolation,
                        &format!("{field}.workflow"),
                        wf,
                        format!(
                            "workflow path `{wf}` must be a relative `.lua` path inside the user config directory without `..`"
                        ),
                    );
                    continue;
                }
            }
        }

        if let Some(title) = title {
            if title.trim().is_empty() {
                ctx.error(
                    DiagnosticKind::InvalidValue,
                    &format!("{field}.title"),
                    "user command `title` cannot be empty",
                );
                continue;
            }
            parsed.insert(
                name.clone(),
                UserCommandConfig {
                    title,
                    action,
                    args,
                    workflow,
                },
            );
            ctx.record_lua_source(&field);
        }
    }

    ctx.config.commands = parsed;
    if !t.entries.is_empty() {
        ctx.record_lua_source("commands");
    }
}

fn parse_keys(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    if !t.is_pure_map() {
        ctx.error(
            DiagnosticKind::InvalidType,
            "keys",
            "keys must be a table mapping key chords to action IDs (or `false` to unbind)",
        );
        return;
    }

    let user_commands: BTreeSet<String> = ctx.config.commands.keys().cloned().collect();
    let mut seen_normalized: HashMap<String, String> = HashMap::new();

    for (raw_chord, val) in &t.entries {
        let field = format!("keys.{raw_chord}");
        let canonical = match parse_chord(raw_chord) {
            Ok(norm) => norm.canonical_string(),
            Err(err) => {
                ctx.error_with_hint(DiagnosticKind::InvalidChord, &field, raw_chord, err);
                continue;
            }
        };

        if let Some(prev_raw) = seen_normalized.insert(canonical.clone(), raw_chord.clone()) {
            ctx.error_with_hint(
                DiagnosticKind::KeybindingConflict,
                &field,
                raw_chord,
                format!(
                    "keybinding `{raw_chord}` conflicts with `{prev_raw}` (both normalize to `{canonical}`)"
                ),
            );
            continue;
        }

        match val {
            LuaVal::Bool(false) => {
                ctx.config.keys.remove(&canonical);
                ctx.user_bound_keys.remove(&canonical);
                ctx.record_lua_source(&field);
            }
            LuaVal::String(action) => {
                if !is_valid_action(action, &user_commands) {
                    ctx.error_with_hint(
                        DiagnosticKind::UnknownAction,
                        &field,
                        action,
                        format!(
                            "unknown action `{action}` bound to `{canonical}` (not in built-in catalog or `user.*` commands)"
                        ),
                    );
                    continue;
                }
                ctx.config.keys.insert(canonical.clone(), action.clone());
                ctx.user_bound_keys.insert(canonical);
                ctx.record_lua_source(&field);
            }
            other => {
                ctx.error(
                    DiagnosticKind::InvalidType,
                    &field,
                    format!(
                        "expected action ID string or `false`, got {}",
                        other.type_name()
                    ),
                );
            }
        }
    }
}

fn parse_global_keys(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    if !t.is_pure_map() {
        ctx.error(
            DiagnosticKind::InvalidType,
            "global_keys",
            "global_keys must be a table mapping desktop chords to `{ label, action }` tables",
        );
        return;
    }

    let user_commands: BTreeSet<String> = ctx.config.commands.keys().cloned().collect();
    let mut seen_normalized: HashMap<String, String> = HashMap::new();
    let mut parsed = BTreeMap::new();

    for (raw_chord, val) in &t.entries {
        let field = format!("global_keys.{raw_chord}");
        let canonical = match parse_chord(raw_chord) {
            Ok(norm) => norm.canonical_string(),
            Err(err) => {
                ctx.error_with_hint(DiagnosticKind::InvalidChord, &field, raw_chord, err);
                continue;
            }
        };

        if let Some(prev_raw) = seen_normalized.insert(canonical.clone(), raw_chord.clone()) {
            ctx.error_with_hint(
                DiagnosticKind::KeybindingConflict,
                &field,
                raw_chord,
                format!(
                    "global key `{raw_chord}` conflicts with `{prev_raw}` (both normalize to `{canonical}`)"
                ),
            );
            continue;
        }

        let Some(gt) = ctx.expect_table(val, &field) else {
            continue;
        };
        ctx.check_unknown_keys(gt, &field, &["label", "action", "args", "override_omarchy"]);

        let label = match gt.entries.get("label") {
            Some(v) => ctx.expect_string(v, &format!("{field}.label")),
            None => {
                ctx.error(
                    DiagnosticKind::GlobalKeyInvalid,
                    &format!("{field}.label"),
                    "global_keys entry requires a non-empty `label` for Which Key export",
                );
                None
            }
        };

        let action = match gt.entries.get("action") {
            Some(v) => ctx.expect_string(v, &format!("{field}.action")),
            None => {
                ctx.error(
                    DiagnosticKind::GlobalKeyInvalid,
                    &format!("{field}.action"),
                    "global_keys entry requires an `action` ID",
                );
                None
            }
        };

        let override_omarchy = gt
            .entries
            .get("override_omarchy")
            .and_then(|v| ctx.expect_bool(v, &format!("{field}.override_omarchy")))
            .unwrap_or(false);

        let mut args = BTreeMap::new();
        if let Some(v) = gt.entries.get("args")
            && let Some(at) = ctx.expect_table(v, &format!("{field}.args"))
        {
            if !at.is_pure_map() {
                ctx.error(
                    DiagnosticKind::InvalidType,
                    &format!("{field}.args"),
                    "global_keys `args` must be a key-value table",
                );
            } else {
                for (ak, av) in &at.entries {
                    match av.to_json() {
                        Ok(jv) => {
                            args.insert(ak.clone(), jv);
                        }
                        Err(err) => ctx.error(
                            DiagnosticKind::InvalidValue,
                            &format!("{field}.args.{ak}"),
                            err,
                        ),
                    }
                }
            }
        }

        let (Some(label), Some(action)) = (label, action) else {
            continue;
        };

        if label.trim().is_empty() {
            ctx.error(
                DiagnosticKind::GlobalKeyInvalid,
                &format!("{field}.label"),
                "global_keys `label` cannot be empty",
            );
            continue;
        }
        if !is_valid_action(&action, &user_commands) {
            ctx.error_with_hint(
                DiagnosticKind::UnknownAction,
                &format!("{field}.action"),
                &action,
                format!("unknown action `{action}` in global_keys `{canonical}`"),
            );
            continue;
        }

        if is_protected_omarchy_chord(&canonical) && !override_omarchy {
            ctx.warning(
                DiagnosticKind::KeybindingConflict,
                &field,
                format!(
                    "global binding `{canonical}` collides with a default Omarchy desktop binding; set `override_omarchy = true` to explicitly replace it"
                ),
            );
        }

        parsed.insert(
            canonical,
            GlobalKeyConfig {
                label,
                action,
                args,
                override_omarchy,
            },
        );
        ctx.record_lua_source(&field);
    }

    ctx.config.global_keys = parsed;
}

fn parse_sites(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    if !t.is_pure_map() {
        ctx.error(
            DiagnosticKind::InvalidType,
            "sites",
            "sites must be a table mapping host patterns to site rules",
        );
        return;
    }

    let mut parsed = std::mem::take(&mut ctx.config.sites);
    for (host, val) in &t.entries {
        let field = format!("sites.{host}");
        if host.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                &field,
                "site host key cannot be empty",
            );
            continue;
        }
        let Some(st) = ctx.expect_table(val, &field) else {
            continue;
        };
        ctx.check_unknown_keys(
            st,
            &field,
            &[
                "passthrough",
                "shield",
                "memory",
                "reader",
                "styler",
                "workspace",
                "profile",
            ],
        );

        let mut rule = parsed.remove(host).unwrap_or_default();

        if let Some(v) = st.entries.get("passthrough")
            && let Some(chords) = ctx.expect_string_list(v, &format!("{field}.passthrough"))
        {
            let mut normalized = Vec::with_capacity(chords.len());
            for (idx, raw) in chords.iter().enumerate() {
                match parse_chord(raw) {
                    Ok(c) => normalized.push(c.canonical_string()),
                    Err(err) => ctx.error_with_hint(
                        DiagnosticKind::InvalidChord,
                        &format!("{field}.passthrough[{}]", idx + 1),
                        raw,
                        err,
                    ),
                }
            }
            rule.passthrough = normalized;
        }

        if let Some(v) = st.entries.get("shield")
            && let Some(s) = ctx.expect_string(v, &format!("{field}.shield"))
        {
            rule.shield = parse_shield_mode(ctx, &s, &format!("{field}.shield"));
        }

        if let Some(v) = st.entries.get("memory")
            && let Some(s) = ctx.expect_string(v, &format!("{field}.memory"))
        {
            match s.as_str() {
                "default" => rule.memory = Some(SiteMemoryPolicy::Default),
                "freeze_only" => rule.memory = Some(SiteMemoryPolicy::FreezeOnly),
                "keep_awake" => rule.memory = Some(SiteMemoryPolicy::KeepAwake),
                _ => ctx.error(
                    DiagnosticKind::InvalidValue,
                    &format!("{field}.memory"),
                    format!("expected `default`, `freeze_only`, or `keep_awake`, got `{s}`"),
                ),
            }
        }

        if let Some(v) = st.entries.get("reader")
            && let Some(rt) = ctx.expect_table(v, &format!("{field}.reader"))
        {
            ctx.check_unknown_keys(rt, &format!("{field}.reader"), &["auto", "strip"]);
            let auto = rt
                .entries
                .get("auto")
                .and_then(|x| ctx.expect_bool(x, &format!("{field}.reader.auto")));
            let strip = rt
                .entries
                .get("strip")
                .and_then(|x| ctx.expect_string_list(x, &format!("{field}.reader.strip")))
                .unwrap_or_default();
            if auto.is_some() {
                ctx.record_lua_source(&format!("{field}.reader.auto"));
            }
            let auto = auto.or_else(|| rule.reader.as_ref()?.auto);
            rule.reader = Some(SiteReaderConfig { auto, strip });
        }
        if let Some(v) = st.entries.get("styler")
            && let Some(t) = ctx.expect_table(v, &format!("{field}.styler"))
        {
            ctx.check_unknown_keys(t, &format!("{field}.styler"), &["auto"]);
            let key = format!("{field}.styler.auto");
            if let Some(v) = t.entries.get("auto")
                && let Some(b) = ctx.expect_bool(v, &key)
            {
                rule.styler.get_or_insert_default().auto = Some(b);
                ctx.record_lua_source(&key);
            }
        }

        if let Some(v) = st.entries.get("workspace")
            && let Some(ws) = ctx.expect_string(v, &format!("{field}.workspace"))
        {
            rule.workspace = Some(ws);
        }

        if let Some(v) = st.entries.get("profile")
            && let Some(prof) = ctx.expect_string(v, &format!("{field}.profile"))
        {
            rule.profile = Some(prof);
        }

        parsed.insert(host.clone(), rule);
        ctx.record_lua_source(&field);
    }

    ctx.config.sites = parsed;
}

fn parse_windows(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "windows", &["detached_fold_rail", "cross_window_search"]);
    if let Some(v) = t.entries.get("detached_fold_rail")
        && let Some(b) = ctx.expect_bool(v, "windows.detached_fold_rail")
    {
        ctx.config.windows.detached_fold_rail = b;
        ctx.record_lua_source("windows.detached_fold_rail");
    }
    if let Some(v) = t.entries.get("cross_window_search")
        && let Some(b) = ctx.expect_bool(v, "windows.cross_window_search")
    {
        ctx.config.windows.cross_window_search = b;
        ctx.record_lua_source("windows.cross_window_search");
    }
}

fn parse_splits(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "splits", &["default_axis", "default_ratio", "animate"]);
    if let Some(v) = t.entries.get("default_axis")
        && let Some(s) = ctx.expect_string(v, "splits.default_axis")
    {
        match s.as_str() {
            "horizontal" => {
                ctx.config.splits.default_axis = SplitAxis::Horizontal;
                ctx.record_lua_source("splits.default_axis");
            }
            "vertical" => {
                ctx.config.splits.default_axis = SplitAxis::Vertical;
                ctx.record_lua_source("splits.default_axis");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "splits.default_axis",
                format!("expected `horizontal` or `vertical`, got `{s}`"),
            ),
        }
    }
    if let Some(v) = t.entries.get("default_ratio")
        && let Some(r) = ctx.expect_f64(v, "splits.default_ratio")
    {
        if !(0.25..=0.75).contains(&r) {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "splits.default_ratio",
                format!("splits.default_ratio {r} must be within 0.25..=0.75"),
            );
        } else {
            ctx.config.splits.default_ratio = r;
            ctx.record_lua_source("splits.default_ratio");
        }
    }
    if let Some(v) = t.entries.get("animate")
        && let Some(b) = ctx.expect_bool(v, "splits.animate")
    {
        ctx.config.splits.animate = b;
        ctx.record_lua_source("splits.animate");
    }
}

fn parse_organization(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "organization",
        &["max_folder_depth", "global_pins_max", "cleanup"],
    );
    if let Some(v) = t.entries.get("max_folder_depth")
        && let Some(n) = ctx.expect_u64(v, "organization.max_folder_depth")
    {
        if !(1..=2).contains(&n) {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "organization.max_folder_depth",
                format!("organization.max_folder_depth must be 1 or 2 (hard cap <= 2), got {n}"),
            );
        } else {
            ctx.config.organization.max_folder_depth = n as u8;
            ctx.record_lua_source("organization.max_folder_depth");
        }
    }
    if let Some(v) = t.entries.get("global_pins_max")
        && let Some(n) = ctx.expect_u64(v, "organization.global_pins_max")
    {
        if n > 12 {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "organization.global_pins_max",
                format!("organization.global_pins_max {n} exceeds supported cap 12"),
            );
        } else {
            ctx.config.organization.global_pins_max = n as usize;
            ctx.config.rail.global_pins_max = n as usize;
            ctx.record_lua_source("organization.global_pins_max");
        }
    }
    if let Some(v) = t.entries.get("cleanup")
        && let Some(ct) = ctx.expect_table(v, "organization.cleanup")
    {
        let cleanup = parse_cleanup(ctx, ct, "organization.cleanup");
        ctx.config.organization.cleanup = cleanup.clone();
        ctx.config.cleanup = cleanup;
    }
}

fn parse_cleanup(ctx: &mut ParserCtx<'_>, t: &LuaTable, prefix: &str) -> CleanupConfig {
    ctx.check_unknown_keys(t, prefix, &["mode", "after", "protect"]);
    let mut cfg = CleanupConfig::default();

    if let Some(v) = t.entries.get("mode") {
        let field = join_path(prefix, "mode");
        if let Some(s) = ctx.expect_string(v, &field) {
            match s.as_str() {
                "off" => {
                    cfg.mode = CleanupMode::Off;
                    ctx.record_lua_source(&field);
                }
                "stash_to_folder" => {
                    cfg.mode = CleanupMode::StashToFolder;
                    ctx.record_lua_source(&field);
                }
                "archive" => {
                    cfg.mode = CleanupMode::Archive;
                    ctx.record_lua_source(&field);
                }
                _ => ctx.error(
                    DiagnosticKind::InvalidValue,
                    &field,
                    format!("expected `off`, `stash_to_folder`, or `archive`, got `{s}`"),
                ),
            }
        }
    }

    if let Some(v) = t.entries.get("after") {
        let field = join_path(prefix, "after");
        if let Some(s) = ctx.expect_string(v, &field) {
            match parse_duration_secs(&s) {
                Ok(secs) => {
                    cfg.after = s;
                    cfg.after_secs = secs;
                    ctx.record_lua_source(&field);
                }
                Err(err) => ctx.error(DiagnosticKind::InvalidValue, &field, err),
            }
        }
    }

    if let Some(v) = t.entries.get("protect") {
        let field = join_path(prefix, "protect");
        if let Some(items) = ctx.expect_string_list(v, &field) {
            let mut prots = Vec::with_capacity(items.len());
            let mut ok = true;
            for (idx, item) in items.iter().enumerate() {
                let item_field = format!("{field}[{}]", idx + 1);
                match item.as_str() {
                    "active" => prots.push(CleanupProtection::Active),
                    "pinned" => prots.push(CleanupProtection::Pinned),
                    "drafts" => prots.push(CleanupProtection::Drafts),
                    "audio" => prots.push(CleanupProtection::Audio),
                    "downloads" => prots.push(CleanupProtection::Downloads),
                    "loans" => prots.push(CleanupProtection::Loans),
                    "splits" => prots.push(CleanupProtection::Splits),
                    other => {
                        ctx.error(
                            DiagnosticKind::InvalidValue,
                            &item_field,
                            format!(
                                "unknown cleanup protection `{other}`; expected one of active, pinned, drafts, audio, downloads, loans, splits"
                            ),
                        );
                        ok = false;
                    }
                }
            }
            if ok {
                cfg.protect = prots;
                ctx.record_lua_source(&field);
            }
        }
    }

    cfg
}

fn parse_memory(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "memory",
        &[
            "lazy_session_restore",
            "freeze_after_sec",
            "hibernate_after_sec",
            "max_live_tabs",
            "protect_pinned",
            "psi_reclaim",
            "zram_proactive_reclaim",
            "agents",
        ],
    );

    if let Some(v) = t.entries.get("lazy_session_restore")
        && let Some(b) = ctx.expect_bool(v, "memory.lazy_session_restore")
    {
        ctx.config.memory.lazy_session_restore = b;
        ctx.record_lua_source("memory.lazy_session_restore");
    }

    if let Some(v) = t.entries.get("freeze_after_sec")
        && let Some(opt) = ctx.expect_optional_sec_timer(v, "memory.freeze_after_sec")
    {
        ctx.config.memory.freeze_after_sec = opt;
        ctx.record_lua_source("memory.freeze_after_sec");
    }

    if let Some(v) = t.entries.get("hibernate_after_sec")
        && let Some(opt) = ctx.expect_optional_sec_timer(v, "memory.hibernate_after_sec")
    {
        ctx.config.memory.hibernate_after_sec = opt;
        ctx.record_lua_source("memory.hibernate_after_sec");
    }

    if let Some(v) = t.entries.get("max_live_tabs")
        && let Some(n) = ctx.expect_u64(v, "memory.max_live_tabs")
    {
        if n == 0 {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "memory.max_live_tabs",
                "memory.max_live_tabs must be >= 1",
            );
        } else {
            ctx.config.memory.max_live_tabs = n as usize;
            ctx.record_lua_source("memory.max_live_tabs");
        }
    }

    if let Some(v) = t.entries.get("protect_pinned")
        && let Some(s) = ctx.expect_string(v, "memory.protect_pinned")
    {
        match s.as_str() {
            "freeze_only" => {
                ctx.config.memory.protect_pinned = ProtectPinnedMode::FreezeOnly;
                ctx.record_lua_source("memory.protect_pinned");
            }
            "keep_awake" => {
                ctx.config.memory.protect_pinned = ProtectPinnedMode::KeepAwake;
                ctx.record_lua_source("memory.protect_pinned");
            }
            "none" => {
                ctx.config.memory.protect_pinned = ProtectPinnedMode::None;
                ctx.record_lua_source("memory.protect_pinned");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "memory.protect_pinned",
                format!("expected `freeze_only`, `keep_awake`, or `none`, got `{s}`"),
            ),
        }
    }

    if let Some(v) = t.entries.get("psi_reclaim")
        && let Some(b) = ctx.expect_bool(v, "memory.psi_reclaim")
    {
        ctx.config.memory.psi_reclaim = b;
        ctx.record_lua_source("memory.psi_reclaim");
    }

    if let Some(v) = t.entries.get("zram_proactive_reclaim")
        && let Some(b) = ctx.expect_bool(v, "memory.zram_proactive_reclaim")
    {
        ctx.config.memory.zram_proactive_reclaim = b;
        ctx.record_lua_source("memory.zram_proactive_reclaim");
    }

    if let Some(v) = t.entries.get("agents")
        && let Some(at) = ctx.expect_table(v, "memory.agents")
    {
        ctx.check_unknown_keys(
            at,
            "memory.agents",
            &["idle_freeze_sec", "idle_suspend_sec"],
        );
        if let Some(av) = at.entries.get("idle_freeze_sec")
            && let Some(opt) = ctx.expect_optional_sec_timer(av, "memory.agents.idle_freeze_sec")
        {
            ctx.config.memory.agents.idle_freeze_sec = opt;
            ctx.record_lua_source("memory.agents.idle_freeze_sec");
        }
        if let Some(av) = at.entries.get("idle_suspend_sec")
            && let Some(opt) = ctx.expect_optional_sec_timer(av, "memory.agents.idle_suspend_sec")
        {
            ctx.config.memory.agents.idle_suspend_sec = opt;
            ctx.record_lua_source("memory.agents.idle_suspend_sec");
        }
    }
}

fn parse_font_family(
    ctx: &mut ParserCtx<'_>,
    t: &LuaTable,
    field: &str,
) -> Option<ReaderFontFamily> {
    let value = ctx.expect_string(t.entries.get("font_family")?, field)?;
    if let Some(family) = ReaderFontFamily::parse(&value) {
        ctx.record_lua_source(field);
        Some(family)
    } else {
        ctx.error(
            DiagnosticKind::InvalidValue,
            field,
            format!("expected `sans`, `serif` or `mono`, got `{value}`"),
        );
        None
    }
}

fn parse_reader(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "reader",
        &[
            "auto_tuned",
            "measure",
            "font_size",
            "font_family",
            "default_mode",
            "copy_format",
            "freeze_tab_after_ms",
            "strip_tracking_params",
        ],
    );

    if let Some(v) = t.entries.get("auto_tuned")
        && let Some(b) = ctx.expect_bool(v, "reader.auto_tuned")
    {
        ctx.config.reader.auto_tuned = b;
        ctx.record_lua_source("reader.auto_tuned");
    }
    if let Some(v) = t.entries.get("measure")
        && let Some(s) = ctx.expect_string(v, "reader.measure")
    {
        match validate_reader_measure(&s) {
            Ok(_) => {
                ctx.config.reader.measure = s;
                ctx.record_lua_source("reader.measure");
            }
            Err(err) => ctx.error(DiagnosticKind::InvalidValue, "reader.measure", err),
        }
    }

    if let Some(v) = t.entries.get("font_size")
        && let Some(sz) = ctx.expect_u32(v, "reader.font_size")
    {
        if !(10..=48).contains(&sz) {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "reader.font_size",
                format!("reader.font_size {sz} must be within 10..=48 px"),
            );
        } else {
            ctx.config.reader.font_size = sz;
            ctx.record_lua_source("reader.font_size");
        }
    }

    if let Some(family) = parse_font_family(ctx, t, "reader.font_family") {
        ctx.config.reader.font_family = family;
    }

    if let Some(v) = t.entries.get("default_mode")
        && let Some(s) = ctx.expect_string(v, "reader.default_mode")
    {
        match s.as_str() {
            "article" => {
                ctx.config.reader.default_mode = ReaderDefaultMode::Article;
                ctx.record_lua_source("reader.default_mode");
            }
            "full" => {
                ctx.config.reader.default_mode = ReaderDefaultMode::Full;
                ctx.record_lua_source("reader.default_mode");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "reader.default_mode",
                format!("expected `article` or `full`, got `{s}`"),
            ),
        }
    }

    if let Some(v) = t.entries.get("copy_format")
        && let Some(s) = ctx.expect_string(v, "reader.copy_format")
    {
        match s.as_str() {
            "source_header" => {
                ctx.config.reader.copy_format = ReaderCopyFormat::SourceHeader;
                ctx.record_lua_source("reader.copy_format");
            }
            "frontmatter" => {
                ctx.config.reader.copy_format = ReaderCopyFormat::Frontmatter;
                ctx.record_lua_source("reader.copy_format");
            }
            "body" => {
                ctx.config.reader.copy_format = ReaderCopyFormat::Body;
                ctx.record_lua_source("reader.copy_format");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "reader.copy_format",
                format!("expected `source_header`, `frontmatter`, or `body`, got `{s}`"),
            ),
        }
    }

    if let Some(v) = t.entries.get("freeze_tab_after_ms")
        && let Some(ms) = ctx.expect_u64(v, "reader.freeze_tab_after_ms")
    {
        ctx.config.reader.freeze_tab_after_ms = ms;
        ctx.record_lua_source("reader.freeze_tab_after_ms");
    }

    if let Some(v) = t.entries.get("strip_tracking_params")
        && let Some(b) = ctx.expect_bool(v, "reader.strip_tracking_params")
    {
        ctx.config.reader.strip_tracking_params = b;
        ctx.record_lua_source("reader.strip_tracking_params");
    }
}

fn parse_reading_list(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "reading_list",
        &[
            "dir",
            "filename",
            "assets",
            "max_assets_mb",
            "open_in_reader",
        ],
    );

    if let Some(v) = t.entries.get("dir")
        && let Some(s) = ctx.expect_string(v, "reading_list.dir")
    {
        if s.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "reading_list.dir",
                "reading_list.dir cannot be empty",
            );
        } else {
            ctx.config.reading_list.dir = s;
            ctx.record_lua_source("reading_list.dir");
        }
    }

    if let Some(v) = t.entries.get("filename")
        && let Some(s) = ctx.expect_string(v, "reading_list.filename")
    {
        if s.trim().is_empty() || s.contains('/') || s.contains('\\') {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "reading_list.filename",
                "reading_list.filename must be a non-empty filename template without path separators",
            );
        } else {
            ctx.config.reading_list.filename = s;
            ctx.record_lua_source("reading_list.filename");
        }
    }

    if let Some(v) = t.entries.get("assets")
        && let Some(s) = ctx.expect_string(v, "reading_list.assets")
    {
        match s.as_str() {
            "local" => {
                ctx.config.reading_list.assets = ReadingListAssetsMode::Local;
                ctx.record_lua_source("reading_list.assets");
            }
            "remote" => {
                ctx.config.reading_list.assets = ReadingListAssetsMode::Remote;
                ctx.record_lua_source("reading_list.assets");
            }
            "none" => {
                ctx.config.reading_list.assets = ReadingListAssetsMode::None;
                ctx.record_lua_source("reading_list.assets");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "reading_list.assets",
                format!("expected `local`, `remote`, or `none`, got `{s}`"),
            ),
        }
    }

    if let Some(v) = t.entries.get("max_assets_mb")
        && let Some(mb) = ctx.expect_u32(v, "reading_list.max_assets_mb")
    {
        ctx.config.reading_list.max_assets_mb = mb;
        ctx.record_lua_source("reading_list.max_assets_mb");
    }

    if let Some(v) = t.entries.get("open_in_reader")
        && let Some(b) = ctx.expect_bool(v, "reading_list.open_in_reader")
    {
        ctx.config.reading_list.open_in_reader = b;
        ctx.record_lua_source("reading_list.open_in_reader");
    }
}

fn parse_sync(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "sync",
        &[
            "mode",
            "device_name",
            "folder",
            "tailscale",
            "bowerbird",
            "include",
        ],
    );

    if let Some(v) = t.entries.get("mode")
        && let Some(s) = ctx.expect_string(v, "sync.mode")
    {
        match s.as_str() {
            "off" => {
                ctx.config.sync.mode = SyncMode::Off;
                ctx.record_lua_source("sync.mode");
            }
            "folder" => {
                ctx.config.sync.mode = SyncMode::Folder;
                ctx.record_lua_source("sync.mode");
            }
            "tailscale" => {
                ctx.config.sync.mode = SyncMode::Tailscale;
                ctx.record_lua_source("sync.mode");
            }
            "bowerbird" => {
                ctx.config.sync.mode = SyncMode::Bowerbird;
                ctx.record_lua_source("sync.mode");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "sync.mode",
                format!("expected `off`, `folder`, `tailscale`, or `bowerbird`, got `{s}`"),
            ),
        }
    }

    if let Some(v) = t.entries.get("device_name")
        && let Some(s) = ctx.expect_string(v, "sync.device_name")
    {
        if s.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "sync.device_name",
                "sync.device_name cannot be empty",
            );
        } else {
            ctx.config.sync.device_name = Some(s);
            ctx.record_lua_source("sync.device_name");
        }
    }

    if let Some(v) = t.entries.get("folder")
        && let Some(ft) = ctx.expect_table(v, "sync.folder")
    {
        ctx.check_unknown_keys(ft, "sync.folder", &["path", "encrypt"]);
        if let Some(fv) = ft.entries.get("path")
            && let Some(p) = ctx.expect_string(fv, "sync.folder.path")
        {
            ctx.config.sync.folder.path = p;
            ctx.record_lua_source("sync.folder.path");
        }
        if let Some(fv) = ft.entries.get("encrypt")
            && let Some(b) = ctx.expect_bool(fv, "sync.folder.encrypt")
        {
            ctx.config.sync.folder.encrypt = b;
            ctx.record_lua_source("sync.folder.encrypt");
        }
    }

    if let Some(v) = t.entries.get("tailscale")
        && let Some(tt) = ctx.expect_table(v, "sync.tailscale")
    {
        ctx.check_unknown_keys(tt, "sync.tailscale", &["relay_peer"]);
        if let Some(tv) = tt.entries.get("relay_peer")
            && let Some(p) = ctx.expect_string(tv, "sync.tailscale.relay_peer")
        {
            ctx.config.sync.tailscale.relay_peer = Some(p);
            ctx.record_lua_source("sync.tailscale.relay_peer");
        }
    }

    if let Some(v) = t.entries.get("bowerbird")
        && let Some(bt) = ctx.expect_table(v, "sync.bowerbird")
    {
        ctx.check_unknown_keys(bt, "sync.bowerbird", &["endpoint"]);
        if let Some(bv) = bt.entries.get("endpoint")
            && let Some(ep) = ctx.expect_string(bv, "sync.bowerbird.endpoint")
        {
            if !ep.starts_with("https://") {
                ctx.error(
                    DiagnosticKind::InvalidValue,
                    "sync.bowerbird.endpoint",
                    "sync.bowerbird.endpoint must use https://",
                );
            } else {
                ctx.config.sync.bowerbird.endpoint = ep;
                ctx.record_lua_source("sync.bowerbird.endpoint");
            }
        }
    }

    if let Some(v) = t.entries.get("include")
        && let Some(it) = ctx.expect_table(v, "sync.include")
    {
        ctx.check_unknown_keys(
            it,
            "sync.include",
            &[
                "bookmarks",
                "pins",
                "reading_list",
                "reading_list_assets",
                "workspaces",
                "open_tabs",
                "extensions",
                "history",
            ],
        );
        if let Some(x) = it.entries.get("bookmarks")
            && let Some(b) = ctx.expect_bool(x, "sync.include.bookmarks")
        {
            ctx.config.sync.include.bookmarks = b;
            ctx.record_lua_source("sync.include.bookmarks");
        }
        if let Some(x) = it.entries.get("pins")
            && let Some(b) = ctx.expect_bool(x, "sync.include.pins")
        {
            ctx.config.sync.include.pins = b;
            ctx.record_lua_source("sync.include.pins");
        }
        if let Some(x) = it.entries.get("reading_list")
            && let Some(b) = ctx.expect_bool(x, "sync.include.reading_list")
        {
            ctx.config.sync.include.reading_list = b;
            ctx.record_lua_source("sync.include.reading_list");
        }
        if let Some(x) = it.entries.get("reading_list_assets")
            && let Some(s) = ctx.expect_string(x, "sync.include.reading_list_assets")
        {
            match s.as_str() {
                "local" => {
                    ctx.config.sync.include.reading_list_assets = SyncAssetsMode::Local;
                    ctx.record_lua_source("sync.include.reading_list_assets");
                }
                "none" => {
                    ctx.config.sync.include.reading_list_assets = SyncAssetsMode::None;
                    ctx.record_lua_source("sync.include.reading_list_assets");
                }
                _ => ctx.error(
                    DiagnosticKind::InvalidValue,
                    "sync.include.reading_list_assets",
                    format!("expected `local` or `none`, got `{s}`"),
                ),
            }
        }
        if let Some(x) = it.entries.get("workspaces")
            && let Some(b) = ctx.expect_bool(x, "sync.include.workspaces")
        {
            ctx.config.sync.include.workspaces = b;
            ctx.record_lua_source("sync.include.workspaces");
        }
        if let Some(x) = it.entries.get("open_tabs")
            && let Some(s) = ctx.expect_string(x, "sync.include.open_tabs")
        {
            match s.as_str() {
                "off" => {
                    ctx.config.sync.include.open_tabs = SyncOpenTabsMode::Off;
                    ctx.record_lua_source("sync.include.open_tabs");
                }
                "device_list" => {
                    ctx.config.sync.include.open_tabs = SyncOpenTabsMode::DeviceList;
                    ctx.record_lua_source("sync.include.open_tabs");
                }
                _ => ctx.error(
                    DiagnosticKind::InvalidValue,
                    "sync.include.open_tabs",
                    format!("expected `off` or `device_list`, got `{s}`"),
                ),
            }
        }
        if let Some(x) = it.entries.get("extensions")
            && let Some(b) = ctx.expect_bool(x, "sync.include.extensions")
        {
            ctx.config.sync.include.extensions = b;
            ctx.record_lua_source("sync.include.extensions");
        }
        if let Some(x) = it.entries.get("history")
            && let Some(b) = ctx.expect_bool(x, "sync.include.history")
        {
            ctx.config.sync.include.history = b;
            ctx.record_lua_source("sync.include.history");
        }
    }
}

fn parse_shield_mode(ctx: &mut ParserCtx<'_>, raw: &str, field: &str) -> Option<ShieldMode> {
    match raw {
        "off" => Some(ShieldMode::Off),
        "standard" => Some(ShieldMode::Standard),
        "strict" => Some(ShieldMode::Strict),
        _ => {
            ctx.error(
                DiagnosticKind::InvalidValue,
                field,
                format!("expected `off`, `standard`, or `strict`, got `{raw}`"),
            );
            None
        }
    }
}

fn parse_shield(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "shield",
        &[
            "mode",
            "cookie_banners",
            "cname_uncloak",
            "debounce",
            "strip_params",
            "https_upgrade",
            "sponsorblock",
            "lists",
            "custom_filters",
        ],
    );

    if let Some(v) = t.entries.get("mode")
        && let Some(s) = ctx.expect_string(v, "shield.mode")
        && let Some(m) = parse_shield_mode(ctx, &s, "shield.mode")
    {
        ctx.config.shield.mode = m;
        ctx.record_lua_source("shield.mode");
    }
    if let Some(v) = t.entries.get("cookie_banners")
        && let Some(b) = ctx.expect_bool(v, "shield.cookie_banners")
    {
        ctx.config.shield.cookie_banners = b;
        ctx.record_lua_source("shield.cookie_banners");
    }
    if let Some(v) = t.entries.get("cname_uncloak")
        && let Some(b) = ctx.expect_bool(v, "shield.cname_uncloak")
    {
        ctx.config.shield.cname_uncloak = b;
        ctx.record_lua_source("shield.cname_uncloak");
    }
    if let Some(v) = t.entries.get("debounce")
        && let Some(b) = ctx.expect_bool(v, "shield.debounce")
    {
        ctx.config.shield.debounce = b;
        ctx.record_lua_source("shield.debounce");
    }
    if let Some(v) = t.entries.get("strip_params")
        && let Some(b) = ctx.expect_bool(v, "shield.strip_params")
    {
        ctx.config.shield.strip_params = b;
        ctx.record_lua_source("shield.strip_params");
    }
    if let Some(v) = t.entries.get("https_upgrade")
        && let Some(b) = ctx.expect_bool(v, "shield.https_upgrade")
    {
        ctx.config.shield.https_upgrade = b;
        ctx.record_lua_source("shield.https_upgrade");
    }
    if let Some(v) = t.entries.get("sponsorblock")
        && let Some(b) = ctx.expect_bool(v, "shield.sponsorblock")
    {
        ctx.config.shield.sponsorblock = b;
        ctx.record_lua_source("shield.sponsorblock");
    }
    if let Some(v) = t.entries.get("lists")
        && let Some(list) = ctx.expect_string_list(v, "shield.lists")
    {
        ctx.config.shield.lists = list;
        ctx.record_lua_source("shield.lists");
    }
    if let Some(v) = t.entries.get("custom_filters")
        && let Some(s) = ctx.expect_string(v, "shield.custom_filters")
    {
        ctx.config.shield.custom_filters = s;
        ctx.record_lua_source("shield.custom_filters");
    }
}

fn parse_extensions(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "extensions",
        &[
            "max_topbar_pins",
            "pinned",
            "read_chromium_native_hosts",
            "allow_in_private",
        ],
    );

    if let Some(v) = t.entries.get("max_topbar_pins")
        && let Some(n) = ctx.expect_u64(v, "extensions.max_topbar_pins")
    {
        if n > 2 {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "extensions.max_topbar_pins",
                format!("extensions.max_topbar_pins hard cap is 0..=2, got {n}"),
            );
        } else {
            ctx.config.extensions.max_topbar_pins = n as usize;
            ctx.record_lua_source("extensions.max_topbar_pins");
        }
    }

    if let Some(v) = t.entries.get("pinned")
        && let Some(list) = ctx.expect_string_list(v, "extensions.pinned")
    {
        ctx.config.extensions.pinned = list;
        ctx.record_lua_source("extensions.pinned");
    }

    if ctx.config.extensions.pinned.len() > ctx.config.extensions.max_topbar_pins {
        ctx.error(
            DiagnosticKind::InvalidValue,
            "extensions.pinned",
            format!(
                "pinned {} extensions, exceeding extensions.max_topbar_pins ({})",
                ctx.config.extensions.pinned.len(),
                ctx.config.extensions.max_topbar_pins
            ),
        );
    }

    if let Some(v) = t.entries.get("read_chromium_native_hosts")
        && let Some(b) = ctx.expect_bool(v, "extensions.read_chromium_native_hosts")
    {
        ctx.config.extensions.read_chromium_native_hosts = b;
        ctx.record_lua_source("extensions.read_chromium_native_hosts");
    }

    if let Some(v) = t.entries.get("allow_in_private")
        && let Some(list) = ctx.expect_string_list(v, "extensions.allow_in_private")
    {
        ctx.config.extensions.allow_in_private = list;
        ctx.record_lua_source("extensions.allow_in_private");
    }
}

fn parse_vault(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "vault", &["backend", "trigger", "clear_clipboard_secs"]);

    if let Some(v) = t.entries.get("backend")
        && let Some(s) = ctx.expect_string(v, "vault.backend")
    {
        match s.as_str() {
            "off" => {
                ctx.config.vault.backend = VaultBackend::Off;
                ctx.record_lua_source("vault.backend");
            }
            "1password" => {
                ctx.config.vault.backend = VaultBackend::OnePassword;
                ctx.record_lua_source("vault.backend");
            }
            "bitwarden" => {
                ctx.config.vault.backend = VaultBackend::Bitwarden;
                ctx.record_lua_source("vault.backend");
            }
            "keepassxc" => {
                ctx.config.vault.backend = VaultBackend::KeePassXc;
                ctx.record_lua_source("vault.backend");
            }
            "pass" => {
                ctx.config.vault.backend = VaultBackend::Pass;
                ctx.record_lua_source("vault.backend");
            }
            "gopass" => {
                ctx.config.vault.backend = VaultBackend::Gopass;
                ctx.record_lua_source("vault.backend");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "vault.backend",
                format!(
                    "expected `off`, `1password`, `bitwarden`, `keepassxc`, `pass`, or `gopass`, got `{s}`"
                ),
            ),
        }
    }

    if let Some(v) = t.entries.get("trigger")
        && let Some(s) = ctx.expect_string(v, "vault.trigger")
    {
        match parse_chord(&s) {
            Ok(c) => {
                ctx.config.vault.trigger = c.canonical_string();
                ctx.record_lua_source("vault.trigger");
            }
            Err(err) => ctx.error(DiagnosticKind::InvalidChord, "vault.trigger", err),
        }
    }

    if let Some(v) = t.entries.get("clear_clipboard_secs")
        && let Some(secs) = ctx.expect_u64(v, "vault.clear_clipboard_secs")
    {
        ctx.config.vault.clear_clipboard_secs = secs;
        ctx.record_lua_source("vault.clear_clipboard_secs");
    }
}

fn parse_passkeys(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "passkeys",
        &["warn_multiple_extensions", "hardware_host"],
    );
    if let Some(v) = t.entries.get("warn_multiple_extensions")
        && let Some(b) = ctx.expect_bool(v, "passkeys.warn_multiple_extensions")
    {
        ctx.config.passkeys.warn_multiple_extensions = b;
        ctx.record_lua_source("passkeys.warn_multiple_extensions");
    }
    if let Some(v) = t.entries.get("hardware_host")
        && let Some(s) = ctx.expect_string(v, "passkeys.hardware_host")
    {
        match s.as_str() {
            "chrome_popup" => {
                ctx.config.passkeys.hardware_host = PasskeyHardwareHost::ChromePopup;
                ctx.record_lua_source("passkeys.hardware_host");
            }
            "gpui_ctap2" => {
                ctx.config.passkeys.hardware_host = PasskeyHardwareHost::GpuiCtap2;
                ctx.record_lua_source("passkeys.hardware_host");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "passkeys.hardware_host",
                format!("expected `chrome_popup` or `gpui_ctap2`, got `{s}`"),
            ),
        }
    }
}

fn parse_peek(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "peek",
        &["enabled", "size", "ephemeral_history", "esc_closes"],
    );
    if let Some(v) = t.entries.get("enabled")
        && let Some(b) = ctx.expect_bool(v, "peek.enabled")
    {
        ctx.config.peek.enabled = b;
        ctx.record_lua_source("peek.enabled");
    }
    if let Some(v) = t.entries.get("size")
        && let Some([w, h]) = ctx.expect_u32_pair(v, "peek.size")
    {
        if w < 320 || h < 240 {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "peek.size",
                format!("peek.size ({w}x{h}) must be at least 320x240"),
            );
        } else {
            ctx.config.peek.size = [w, h];
            ctx.record_lua_source("peek.size");
        }
    }
    if let Some(v) = t.entries.get("ephemeral_history")
        && let Some(b) = ctx.expect_bool(v, "peek.ephemeral_history")
    {
        ctx.config.peek.ephemeral_history = b;
        ctx.record_lua_source("peek.ephemeral_history");
    }
    if let Some(v) = t.entries.get("esc_closes")
        && let Some(s) = ctx.expect_string(v, "peek.esc_closes")
    {
        match s.as_str() {
            "when_clean" => {
                ctx.config.peek.esc_closes = PeekEscCloses::WhenClean;
                ctx.record_lua_source("peek.esc_closes");
            }
            "always" => {
                ctx.config.peek.esc_closes = PeekEscCloses::Always;
                ctx.record_lua_source("peek.esc_closes");
            }
            "never" => {
                ctx.config.peek.esc_closes = PeekEscCloses::Never;
                ctx.record_lua_source("peek.esc_closes");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "peek.esc_closes",
                format!("expected `when_clean`, `always`, or `never`, got `{s}`"),
            ),
        }
    }
}

fn parse_external_link_focus(
    ctx: &mut ParserCtx<'_>,
    raw: &str,
    field: &str,
) -> Option<ExternalLinkFocus> {
    match raw {
        "activate" => Some(ExternalLinkFocus::Activate),
        "background" => Some(ExternalLinkFocus::Background),
        _ => {
            ctx.error(
                DiagnosticKind::InvalidValue,
                field,
                format!("expected `activate` or `background`, got `{raw}`"),
            );
            None
        }
    }
}

fn parse_external_links(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "external_links",
        &[
            "default_target",
            "focus",
            "reuse_existing_tab",
            "oauth_guard",
        ],
    );
    if let Some(v) = t.entries.get("default_target")
        && let Some(s) = ctx.expect_string(v, "external_links.default_target")
    {
        if s.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "external_links.default_target",
                "external_links.default_target cannot be empty",
            );
        } else {
            ctx.config.external_links.default_target = s;
            ctx.record_lua_source("external_links.default_target");
        }
    }
    if let Some(v) = t.entries.get("focus")
        && let Some(s) = ctx.expect_string(v, "external_links.focus")
        && let Some(f) = parse_external_link_focus(ctx, &s, "external_links.focus")
    {
        ctx.config.external_links.focus = f;
        ctx.record_lua_source("external_links.focus");
    }
    if let Some(v) = t.entries.get("reuse_existing_tab")
        && let Some(b) = ctx.expect_bool(v, "external_links.reuse_existing_tab")
    {
        ctx.config.external_links.reuse_existing_tab = b;
        ctx.record_lua_source("external_links.reuse_existing_tab");
    }
    if let Some(v) = t.entries.get("oauth_guard")
        && let Some(b) = ctx.expect_bool(v, "external_links.oauth_guard")
    {
        ctx.config.external_links.oauth_guard = b;
        ctx.record_lua_source("external_links.oauth_guard");
    }
}

fn parse_routing(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "routing",
        &["on_ambiguous", "apply_to_internal", "rules"],
    );

    if let Some(v) = t.entries.get("on_ambiguous")
        && let Some(s) = ctx.expect_string(v, "routing.on_ambiguous")
    {
        match s.as_str() {
            "last_active" => {
                ctx.config.routing.on_ambiguous = RoutingAmbiguousPolicy::LastActive;
                ctx.record_lua_source("routing.on_ambiguous");
            }
            "ask" => {
                ctx.config.routing.on_ambiguous = RoutingAmbiguousPolicy::Ask;
                ctx.record_lua_source("routing.on_ambiguous");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "routing.on_ambiguous",
                format!("expected `last_active` or `ask`, got `{s}`"),
            ),
        }
    }

    if let Some(v) = t.entries.get("apply_to_internal") {
        match v {
            LuaVal::Bool(false) => {
                ctx.config.routing.apply_to_internal = RoutingInternalPolicy::Off;
                ctx.record_lua_source("routing.apply_to_internal");
            }
            LuaVal::String(s) if s == "off" => {
                ctx.config.routing.apply_to_internal = RoutingInternalPolicy::Off;
                ctx.record_lua_source("routing.apply_to_internal");
            }
            LuaVal::String(s) if s == "hint" => {
                ctx.config.routing.apply_to_internal = RoutingInternalPolicy::Hint;
                ctx.record_lua_source("routing.apply_to_internal");
            }
            other => ctx.error(
                DiagnosticKind::InvalidValue,
                "routing.apply_to_internal",
                format!(
                    "expected `false`, `off`, or `hint`, got {}",
                    other.type_name()
                ),
            ),
        }
    }

    if let Some(v) = t.entries.get("rules")
        && let Some(rt) = ctx.expect_table(v, "routing.rules")
    {
        if !rt.is_pure_sequence() {
            ctx.error(
                DiagnosticKind::InvalidType,
                "routing.rules",
                "routing.rules must be an array of rule tables",
            );
            return;
        }
        let mut rules = Vec::with_capacity(rt.sequence.len());
        for (idx, item) in rt.sequence.iter().enumerate() {
            let prefix = format!("routing.rules[{}]", idx + 1);
            let Some(rule_tbl) = ctx.expect_table(item, &prefix) else {
                continue;
            };
            ctx.check_unknown_keys(
                rule_tbl,
                &prefix,
                &[
                    "host",
                    "path",
                    "source_app",
                    "scheme",
                    "workspace",
                    "profile",
                    "focus",
                ],
            );
            let host = rule_tbl
                .entries
                .get("host")
                .and_then(|x| ctx.expect_string(x, &format!("{prefix}.host")));
            let path = rule_tbl
                .entries
                .get("path")
                .and_then(|x| ctx.expect_string(x, &format!("{prefix}.path")));
            let source_app = rule_tbl
                .entries
                .get("source_app")
                .and_then(|x| ctx.expect_string(x, &format!("{prefix}.source_app")));
            let scheme = rule_tbl
                .entries
                .get("scheme")
                .and_then(|x| ctx.expect_string(x, &format!("{prefix}.scheme")));
            let workspace = match rule_tbl.entries.get("workspace") {
                Some(x) => ctx.expect_string(x, &format!("{prefix}.workspace")),
                None => {
                    ctx.error(
                        DiagnosticKind::InvalidValue,
                        &format!("{prefix}.workspace"),
                        "routing rule requires target `workspace` (e.g. `ginger` or `active`)",
                    );
                    None
                }
            };
            let profile = rule_tbl
                .entries
                .get("profile")
                .and_then(|x| ctx.expect_string(x, &format!("{prefix}.profile")));
            let focus = rule_tbl
                .entries
                .get("focus")
                .and_then(|x| ctx.expect_string(x, &format!("{prefix}.focus")))
                .and_then(|s| parse_external_link_focus(ctx, &s, &format!("{prefix}.focus")));

            if host.is_none() && path.is_none() && source_app.is_none() && scheme.is_none() {
                ctx.error(
                    DiagnosticKind::InvalidValue,
                    &prefix,
                    "routing rule must specify at least one matcher (`host`, `path`, `source_app`, or `scheme`)",
                );
                continue;
            }
            if let Some(workspace) = workspace {
                if workspace.trim().is_empty() {
                    ctx.error(
                        DiagnosticKind::InvalidValue,
                        &format!("{prefix}.workspace"),
                        "routing rule `workspace` cannot be empty",
                    );
                    continue;
                }
                rules.push(RoutingRuleConfig {
                    host,
                    path,
                    source_app,
                    scheme,
                    workspace,
                    profile,
                    focus,
                });
            }
        }
        ctx.config.routing.rules = rules;
        ctx.record_lua_source("routing.rules");
    }
}

fn parse_downloads(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "downloads",
        &["dir", "ask_where", "pill_linger_secs", "write_origin_xattr"],
    );
    if let Some(v) = t.entries.get("dir")
        && let Some(s) = ctx.expect_string(v, "downloads.dir")
    {
        if s.trim().is_empty() {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "downloads.dir",
                "downloads.dir cannot be empty",
            );
        } else {
            ctx.config.downloads.dir = s;
            ctx.record_lua_source("downloads.dir");
        }
    }
    if let Some(v) = t.entries.get("ask_where")
        && let Some(b) = ctx.expect_bool(v, "downloads.ask_where")
    {
        ctx.config.downloads.ask_where = b;
        ctx.record_lua_source("downloads.ask_where");
    }
    if let Some(v) = t.entries.get("pill_linger_secs")
        && let Some(s) = ctx.expect_u64(v, "downloads.pill_linger_secs")
    {
        ctx.config.downloads.pill_linger_secs = s;
        ctx.record_lua_source("downloads.pill_linger_secs");
    }
    if let Some(v) = t.entries.get("write_origin_xattr")
        && let Some(b) = ctx.expect_bool(v, "downloads.write_origin_xattr")
    {
        ctx.config.downloads.write_origin_xattr = b;
        ctx.record_lua_source("downloads.write_origin_xattr");
    }
}

fn parse_media(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "media", &["mpris", "mpris_private", "autoplay"]);
    if let Some(v) = t.entries.get("mpris")
        && let Some(b) = ctx.expect_bool(v, "media.mpris")
    {
        ctx.config.media.mpris = b;
        ctx.record_lua_source("media.mpris");
    }
    if let Some(v) = t.entries.get("mpris_private")
        && let Some(s) = ctx.expect_string(v, "media.mpris_private")
    {
        match s.as_str() {
            "hide" => {
                ctx.config.media.mpris_private = MprisPrivateMode::Hide;
                ctx.record_lua_source("media.mpris_private");
            }
            "generic" => {
                ctx.config.media.mpris_private = MprisPrivateMode::Generic;
                ctx.record_lua_source("media.mpris_private");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "media.mpris_private",
                format!("expected `hide` or `generic`, got `{s}`"),
            ),
        }
    }
    if let Some(v) = t.entries.get("autoplay")
        && let Some(s) = ctx.expect_string(v, "media.autoplay")
    {
        match s.as_str() {
            "allow" => {
                ctx.config.media.autoplay = AutoplayPolicy::Allow;
                ctx.record_lua_source("media.autoplay");
            }
            "block_audible" => {
                ctx.config.media.autoplay = AutoplayPolicy::BlockAudible;
                ctx.record_lua_source("media.autoplay");
            }
            "block_all" => {
                ctx.config.media.autoplay = AutoplayPolicy::BlockAll;
                ctx.record_lua_source("media.autoplay");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "media.autoplay",
                format!("expected `allow`, `block_audible`, or `block_all`, got `{s}`"),
            ),
        }
    }
}

fn parse_pip(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(
        t,
        "pip",
        &["auto", "size", "corner", "pin_across_workspaces"],
    );
    if let Some(v) = t.entries.get("auto")
        && let Some(s) = ctx.expect_string(v, "pip.auto")
    {
        match s.as_str() {
            "off" => {
                ctx.config.pip.auto = PipAutoMode::Off;
                ctx.record_lua_source("pip.auto");
            }
            "meetings" => {
                ctx.config.pip.auto = PipAutoMode::Meetings;
                ctx.record_lua_source("pip.auto");
            }
            "media" => {
                ctx.config.pip.auto = PipAutoMode::Media;
                ctx.record_lua_source("pip.auto");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "pip.auto",
                format!("expected `off`, `meetings`, or `media`, got `{s}`"),
            ),
        }
    }
    if let Some(v) = t.entries.get("size")
        && let Some([w, h]) = ctx.expect_u32_pair(v, "pip.size")
    {
        if w < 160 || h < 90 {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "pip.size",
                format!("pip.size ({w}x{h}) must be at least 160x90"),
            );
        } else {
            ctx.config.pip.size = [w, h];
            ctx.record_lua_source("pip.size");
        }
    }
    if let Some(v) = t.entries.get("corner")
        && let Some(s) = ctx.expect_string(v, "pip.corner")
    {
        match s.as_str() {
            "top_right" => {
                ctx.config.pip.corner = PipCorner::TopRight;
                ctx.record_lua_source("pip.corner");
            }
            "bottom_right" => {
                ctx.config.pip.corner = PipCorner::BottomRight;
                ctx.record_lua_source("pip.corner");
            }
            "top_left" => {
                ctx.config.pip.corner = PipCorner::TopLeft;
                ctx.record_lua_source("pip.corner");
            }
            "bottom_left" => {
                ctx.config.pip.corner = PipCorner::BottomLeft;
                ctx.record_lua_source("pip.corner");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "pip.corner",
                format!(
                    "expected `top_right`, `bottom_right`, `top_left`, or `bottom_left`, got `{s}`"
                ),
            ),
        }
    }
    if let Some(v) = t.entries.get("pin_across_workspaces")
        && let Some(b) = ctx.expect_bool(v, "pip.pin_across_workspaces")
    {
        ctx.config.pip.pin_across_workspaces = b;
        ctx.record_lua_source("pip.pin_across_workspaces");
    }
}

fn parse_history(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "history", &["days", "excerpts"]);
    if let Some(v) = t.entries.get("days")
        && let Some(d) = ctx.expect_u32(v, "history.days")
    {
        ctx.config.history.days = d;
        ctx.record_lua_source("history.days");
    }
    if let Some(v) = t.entries.get("excerpts")
        && let Some(s) = ctx.expect_string(v, "history.excerpts")
    {
        match s.as_str() {
            "off" => {
                ctx.config.history.excerpts = HistoryExcerptsMode::Off;
                ctx.record_lua_source("history.excerpts");
            }
            "opt_in" => {
                ctx.config.history.excerpts = HistoryExcerptsMode::OptIn;
                ctx.record_lua_source("history.excerpts");
            }
            "on" => {
                ctx.config.history.excerpts = HistoryExcerptsMode::On;
                ctx.record_lua_source("history.excerpts");
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "history.excerpts",
                format!("expected `off`, `opt_in`, or `on`, got `{s}`"),
            ),
        }
    }
}

fn parse_automation(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "automation", &["default_access", "timeout_ms"]);
    if let Some(v) = t.entries.get("default_access")
        && let Some(s) = ctx.expect_string(v, "automation.default_access")
    {
        match s.as_str() {
            "ask" => {
                ctx.config.automation.default_access = AutomationDefaultAccess::Ask;
                ctx.record_lua_source("automation.default_access");
            }
            "deny" => {
                ctx.config.automation.default_access = AutomationDefaultAccess::Deny;
                ctx.record_lua_source("automation.default_access");
            }
            "allow" | "always" | "auto" | "auto_approve" => {
                ctx.error_with_hint(
                    DiagnosticKind::SecurityViolation,
                    "automation.default_access",
                    &s,
                    format!(
                        "automation.default_access `{s}` is forbidden: configuration cannot auto-approve external clients; use `ask` or `deny`"
                    ),
                );
            }
            _ => ctx.error(
                DiagnosticKind::InvalidValue,
                "automation.default_access",
                format!("expected `ask` or `deny`, got `{s}`"),
            ),
        }
    }

    if let Some(v) = t.entries.get("timeout_ms")
        && let Some(ms) = ctx.expect_u64(v, "automation.timeout_ms")
    {
        if ms < 100 {
            ctx.error(
                DiagnosticKind::InvalidValue,
                "automation.timeout_ms",
                format!("automation.timeout_ms must be >= 100 ms, got {ms}"),
            );
        } else {
            ctx.config.automation.timeout_ms = ms;
            ctx.record_lua_source("automation.timeout_ms");
        }
    }
}

fn parse_lenses(ctx: &mut ParserCtx<'_>, t: &LuaTable) {
    ctx.check_unknown_keys(t, "lenses", &["auto_enable", "dir", "overrides"]);
    if let Some(v) = t.entries.get("auto_enable")
        && let Some(list) = ctx.expect_string_list(v, "lenses.auto_enable")
    {
        ctx.config.lenses.auto_enable = list;
        ctx.record_lua_source("lenses.auto_enable");
    }
    if let Some(v) = t.entries.get("dir")
        && let Some(s) = ctx.expect_string(v, "lenses.dir")
    {
        ctx.config.lenses.dir = s;
        ctx.record_lua_source("lenses.dir");
    }
    if let Some(v) = t.entries.get("overrides")
        && let Some(ot) = ctx.expect_table(v, "lenses.overrides")
    {
        if !ot.is_pure_map() {
            ctx.error(
                DiagnosticKind::InvalidType,
                "lenses.overrides",
                "lenses.overrides must be a table mapping lens IDs to option tables",
            );
            return;
        }
        let mut overrides = BTreeMap::new();
        for (lens_id, lens_val) in &ot.entries {
            let lfield = format!("lenses.overrides.{lens_id}");
            if let Some(lt) = ctx.expect_table(lens_val, &lfield) {
                if !lt.is_pure_map() {
                    ctx.error(
                        DiagnosticKind::InvalidType,
                        &lfield,
                        "lens override entry must be a key-value table",
                    );
                    continue;
                }
                let mut opts = BTreeMap::new();
                for (ok, ov) in &lt.entries {
                    match ov.to_json() {
                        Ok(jv) => {
                            opts.insert(ok.clone(), jv);
                        }
                        Err(err) => {
                            ctx.error(DiagnosticKind::InvalidValue, &format!("{lfield}.{ok}"), err)
                        }
                    }
                }
                overrides.insert(lens_id.clone(), opts);
            }
        }
        ctx.config.lenses.overrides = overrides;
        ctx.record_lua_source("lenses.overrides");
    }
}

// ---------------------------------------------------------------------------
// Cross-reference validation (profiles, workspaces)
// ---------------------------------------------------------------------------

fn validate_cross_references(ctx: &mut ParserCtx<'_>) {
    // 1. browsing.default_profile must exist in known_profiles.
    let default_profile = ctx.config.browsing.default_profile.clone();
    if !ctx.known_profiles.contains(&default_profile) {
        ctx.error_with_hint(
            DiagnosticKind::UnknownProfile,
            "browsing.default_profile",
            &default_profile,
            format!(
                "unknown default profile `{default_profile}` (available profiles: {})",
                format_set(ctx.known_profiles)
            ),
        );
    }

    // 2. workspaces[i].profile must exist when explicitly specified.
    let workspace_profiles: Vec<(usize, String, Option<String>)> = ctx
        .config
        .workspaces
        .iter()
        .enumerate()
        .map(|(i, w)| (i, w.name.clone(), w.profile.clone()))
        .collect();
    for (idx, ws_name, prof) in workspace_profiles {
        if let Some(profile) = prof
            && !ctx.known_profiles.contains(&profile)
        {
            ctx.error_with_hint(
                DiagnosticKind::UnknownProfile,
                &format!("workspaces[{}].profile", idx + 1),
                &profile,
                format!(
                    "workspace `{ws_name}` references unknown profile `{profile}` (available profiles: {}); refusing to silently fall back",
                    format_set(ctx.known_profiles)
                ),
            );
        }
    }

    // 3. sites[host].profile must exist when explicitly specified.
    let site_profiles: Vec<(String, String)> = ctx
        .config
        .sites
        .iter()
        .filter_map(|(host, rule)| rule.profile.clone().map(|p| (host.clone(), p)))
        .collect();
    for (host, profile) in site_profiles {
        if !ctx.known_profiles.contains(&profile) {
            ctx.error_with_hint(
                DiagnosticKind::UnknownProfile,
                &format!("sites.{host}.profile"),
                &profile,
                format!(
                    "site rule `{host}` references unknown profile `{profile}` (available profiles: {})",
                    format_set(ctx.known_profiles)
                ),
            );
        }
    }

    // 4. routing.rules[i].profile must exist when explicitly specified, and warn
    //    if workspace target is not `"active"` and not among declared workspaces when workspaces are configured.
    let configured_workspaces: BTreeSet<String> = ctx
        .config
        .workspaces
        .iter()
        .map(|w| w.name.clone())
        .collect();
    let routing_rules: Vec<(usize, String, Option<String>)> = ctx
        .config
        .routing
        .rules
        .iter()
        .enumerate()
        .map(|(i, r)| (i, r.workspace.clone(), r.profile.clone()))
        .collect();
    for (idx, target_ws, prof) in routing_rules {
        if let Some(profile) = prof
            && !ctx.known_profiles.contains(&profile)
        {
            ctx.error_with_hint(
                DiagnosticKind::UnknownProfile,
                &format!("routing.rules[{}].profile", idx + 1),
                &profile,
                format!(
                    "routing rule references unknown profile `{profile}` (available profiles: {})",
                    format_set(ctx.known_profiles)
                ),
            );
        }
        if !configured_workspaces.is_empty()
            && target_ws != "active"
            && !configured_workspaces.contains(&target_ws)
        {
            ctx.warning(
                DiagnosticKind::UnknownWorkspace,
                &format!("routing.rules[{}].workspace", idx + 1),
                format!(
                    "routing rule targets workspace `{target_ws}`, which is not declared in `workspaces`"
                ),
            );
        }
    }
}

fn format_set(set: &BTreeSet<String>) -> String {
    set.iter().cloned().collect::<Vec<_>>().join(", ")
}

fn is_valid_user_command_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with("user.") {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn is_safe_relative_workflow_path(raw: &str) -> bool {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.starts_with('~')
        || raw.contains('\0')
        || raw.contains('\\')
        || !raw.ends_with(".lua")
    {
        return false;
    }
    Path::new(raw)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn closest_match<'a>(needle: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let mut best: Option<(&'a str, usize)> = None;
    for &cand in candidates {
        let dist = levenshtein(needle, cand);
        if dist <= 3 && best.is_none_or(|(_, best_d)| dist < best_d) {
            best = Some((cand, dist));
        }
    }
    best.map(|(s, _)| s)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];

    for (i, &ac) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

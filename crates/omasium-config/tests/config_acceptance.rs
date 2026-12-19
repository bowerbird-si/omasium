//! Comprehensive unit & acceptance test suite for `omasium-config`
//! (`BWB-1487`, `BWB-1488`, `BWB-1489` and `docs/configuration.md` §Acceptance checks 1–5).

use omasium_config::{
    AutomationDefaultAccess, AutoplayPolicy, CleanupMode, ConfigManager, DEFAULT_PROFILE_NAME,
    DiagnosticKind, DiagnosticSeverity, ExternalLinkFocus, HistoryExcerptsMode, MprisPrivateMode,
    PanelDockMode, PanelTab, PasskeyHardwareHost, PeekEscCloses, PipAutoMode, PipCorner,
    ProtectPinnedMode, RailNumbersMode, ReaderCopyFormat, ReaderDefaultMode, ReaderFontFamily,
    ReadingListAssetsMode, RoutingAmbiguousPolicy, RoutingInternalPolicy, SandboxLimits,
    ShieldMode, SiteMemoryPolicy, SplitAxis, SyncMode, TabDetailsMode, TopbarMode,
    UiOverrideStatus, ValueSource, VaultBackend,
};
use std::fs;
use tempfile::TempDir;

const DOCS_EXAMPLE_CONFIG: &str = r#"
local github = "https://github.com"
local queue = github .. "/pulls/review-requested"

return {
  version = 1,
  appearance = {
    theme = "omarchy",
    rail = { visible = true, numbers = "hold_ctrl" },
    tab_details = "closed",
  },

  browsing = {
    default_profile = "Main",
    restore_tabs = true,
    search_url = "https://duckduckgo.com/?q={query}",
  },

  workspaces = {
    { name = "Reading" },
    {
      name = "shell",
      project = { repo = "~/Projects/shell" },
      desktop = { display = "laptop", slot = 2 },
      pins = { { title = "Reviews", url = queue } },
    },
    {
      name = "ginger",
      project = { t3 = "ginger" },
      profile = "Studio",
    },
  },

  commands = {
    review_queue = {
      title = "Open review queue",
      action = "tab.open",
      args = { url = queue },
    },
  },

  keys = {
    ["Ctrl+Shift+B"] = "rail.toggle",
    ["Ctrl+Shift+."] = "details.toggle",
    ["Ctrl+Shift+J"] = "workspace.switcher",
    ["Ctrl+Shift+Y"] = "user.review_queue",
  },
  sites = {
    ["github.com"] = { passthrough = { "Ctrl+K" } },
  },

  history = { days = 30, excerpts = "opt_in" },
  automation = { default_access = "ask", timeout_ms = 10000 },
}
"#;

// ---------------------------------------------------------------------------
// Acceptance Check 1: Zero config file startup
// ---------------------------------------------------------------------------

#[test]
fn acceptance_1_start_without_config_file_uses_clean_defaults() {
    let tmp = TempDir::new().expect("tempdir");
    let mut mgr = ConfigManager::new(tmp.path().to_path_buf());

    let outcome = mgr.load_initial();
    assert!(!outcome.file_existed);
    assert!(!outcome.applied_lua);
    assert!(outcome.diagnostics.is_empty());

    let cfg = mgr.config();
    assert_eq!(cfg.version, 1);
    assert_eq!(cfg.browsing.default_profile, DEFAULT_PROFILE_NAME);
    assert!(cfg.browsing.restore_tabs);
    assert!(cfg.workspaces.is_empty());
    assert_eq!(cfg.appearance.theme, "omarchy");
    assert_eq!(cfg.sync.mode, SyncMode::Off);
    assert_eq!(cfg.cleanup.mode, CleanupMode::Off);
    assert_eq!(cfg.pip.auto, PipAutoMode::Off);
    assert_eq!(cfg.vault.backend, VaultBackend::Off);
    assert_eq!(cfg.shield.mode, ShieldMode::Standard);
    assert_eq!(cfg.automation.default_access, AutomationDefaultAccess::Ask);
    assert_eq!(cfg.keys.get("Ctrl+T").map(String::as_str), Some("tab.open"));

    let explained = mgr
        .get_value("browsing.default_profile")
        .expect("default_profile explained");
    assert_eq!(explained.value, serde_json::json!("Main"));
    assert_eq!(explained.source, ValueSource::Default);
    assert!(!explained.managed_by_lua);
}

// ---------------------------------------------------------------------------
// Acceptance Check 2: Load the docs/configuration.md example
// ---------------------------------------------------------------------------

#[test]
fn acceptance_2_load_docs_example_workspaces_commands_and_keys() {
    let tmp = TempDir::new().expect("tempdir");
    fs::write(tmp.path().join("config.lua"), DOCS_EXAMPLE_CONFIG).expect("write config");

    let mut mgr = ConfigManager::new(tmp.path().to_path_buf()).with_known_profiles(["Studio"]);
    let outcome = mgr.load_initial();
    assert!(outcome.file_existed);
    assert!(outcome.applied_lua);
    assert!(
        outcome.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        outcome.diagnostics
    );

    let cfg = mgr.config();
    assert_eq!(cfg.workspace_profile("Reading"), Some("Main"));
    assert_eq!(cfg.workspace_profile("shell"), Some("Main"));
    assert_eq!(cfg.workspace_profile("ginger"), Some("Studio"));

    // User command registered under `user.review_queue`
    assert_eq!(cfg.user_command_ids(), vec!["user.review_queue".to_owned()]);
    let review_cmd = cfg.commands.get("review_queue").expect("review_queue cmd");
    assert_eq!(review_cmd.title, "Open review queue");
    assert_eq!(review_cmd.action.as_deref(), Some("tab.open"));
    assert_eq!(
        review_cmd.args.get("url"),
        Some(&serde_json::json!(
            "https://github.com/pulls/review-requested"
        ))
    );

    // User keybinding added while omitted built-in bindings remain available
    assert_eq!(
        cfg.keys.get("Ctrl+Shift+Y").map(String::as_str),
        Some("user.review_queue")
    );
    assert_eq!(cfg.keys.get("Ctrl+T").map(String::as_str), Some("tab.open"));
    assert_eq!(
        cfg.keys.get("Ctrl+Alt+R").map(String::as_str),
        Some("reader.toggle")
    );

    // Site passthrough preserved
    let effective_keys = mgr.effective_keys();
    assert_eq!(
        effective_keys.site_passthrough.get("github.com"),
        Some(&vec!["Ctrl+K".to_owned()])
    );

    // Provenance tracks Lua source file
    let explained = mgr
        .get_value("browsing.default_profile")
        .expect("default_profile explained");
    assert!(explained.managed_by_lua);
    assert!(matches!(explained.source, ValueSource::LuaFile { .. }));
}

// ---------------------------------------------------------------------------
// Acceptance Check 3: Change ginger's profile on reload -> open tabs keep Studio
// ---------------------------------------------------------------------------

#[test]
fn acceptance_3_reload_workspace_profile_change_applies_to_new_tabs_only() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg_path = tmp.path().join("config.lua");
    fs::write(&cfg_path, DOCS_EXAMPLE_CONFIG).expect("write initial");

    let mut mgr =
        ConfigManager::new(tmp.path().to_path_buf()).with_known_profiles(["Studio", "ClientB"]);
    assert!(mgr.load_initial().applied_lua);

    // Simulate an open tab launched in `ginger` before reload: it holds its actual profile.
    let open_ginger_tab_profile = mgr
        .config()
        .workspace_profile("ginger")
        .expect("ginger")
        .to_owned();
    assert_eq!(open_ginger_tab_profile, "Studio");

    // Change ginger's profile to ClientB and reload.
    let updated = DOCS_EXAMPLE_CONFIG.replace(r#"profile = "Studio""#, r#"profile = "ClientB""#);
    fs::write(&cfg_path, updated).expect("write updated");

    let reload = mgr.reload();
    assert!(reload.applied);
    assert!(!reload.kept_last_good);
    let diff = reload.diff.expect("reload diff");
    assert_eq!(diff.workspace_profile_changes.len(), 1);
    let change = &diff.workspace_profile_changes[0];
    assert_eq!(change.workspace, "ginger");
    assert_eq!(change.previous_profile, "Studio");
    assert_eq!(change.new_profile, "ClientB");
    assert!(change.applies_to_new_tabs_only);

    // Open tab retains Studio while newly opened tabs use ClientB.
    assert_eq!(open_ginger_tab_profile, "Studio");
    let new_ginger_tab_profile = mgr.config().workspace_profile("ginger").expect("ginger");
    assert_eq!(new_ginger_tab_profile, "ClientB");
}

// ---------------------------------------------------------------------------
// Acceptance Check 4: Misspelled field or unknown action retains last-good config
// ---------------------------------------------------------------------------

#[test]
fn acceptance_4_invalid_field_or_unknown_action_retains_last_good_bindings() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg_path = tmp.path().join("config.lua");
    fs::write(&cfg_path, DOCS_EXAMPLE_CONFIG).expect("write good config");

    let mut mgr = ConfigManager::new(tmp.path().to_path_buf()).with_known_profiles(["Studio"]);
    assert!(mgr.load_initial().applied_lua);
    assert_eq!(
        mgr.config().keys.get("Ctrl+Shift+Y").map(String::as_str),
        Some("user.review_queue")
    );

    // Introduce both a misspelled field (`appearence`) and an unknown action (`tab.nonexistent`).
    let broken = r#"
return {
  version = 1,
  appearence = { theme = "gruvbox" },
  keys = {
    ["Ctrl+Shift+Y"] = "tab.nonexistent",
  },
}
"#;
    fs::write(&cfg_path, broken).expect("write broken config");

    let reload = mgr.reload();
    assert!(!reload.applied);
    assert!(reload.kept_last_good);
    assert!(reload.diff.is_none());

    // Both diagnostics reported in one validation pass with file, line, field, and reason.
    let unknown_field = reload
        .diagnostics
        .iter()
        .find(|d| d.kind == DiagnosticKind::UnknownField)
        .expect("unknown field diagnostic");
    assert_eq!(unknown_field.file.as_deref(), Some(cfg_path.as_path()));
    assert!(unknown_field.line.is_some());
    assert_eq!(unknown_field.field.as_deref(), Some("appearence"));
    assert!(
        unknown_field.message.contains("appearance"),
        "expected typo suggestion in: {}",
        unknown_field.message
    );

    let unknown_action = reload
        .diagnostics
        .iter()
        .find(|d| d.kind == DiagnosticKind::UnknownAction)
        .expect("unknown action diagnostic");
    assert_eq!(unknown_action.file.as_deref(), Some(cfg_path.as_path()));
    assert!(unknown_action.line.is_some());
    assert_eq!(unknown_action.field.as_deref(), Some("keys.Ctrl+Shift+Y"));

    // Last-good active config and bindings survive intact.
    assert_eq!(
        mgr.config().keys.get("Ctrl+Shift+Y").map(String::as_str),
        Some("user.review_queue")
    );
    assert_eq!(mgr.config().workspace_profile("ginger"), Some("Studio"));
}

// ---------------------------------------------------------------------------
// Acceptance Check 5: Repo-local Lua ignored; reload never consents to pending client
// ---------------------------------------------------------------------------

#[test]
fn acceptance_5_repo_local_lua_ignored_and_reload_never_consents() {
    let user_cfg_dir = TempDir::new().expect("user config dir");
    let fake_repo_dir = TempDir::new().expect("fake repo dir");

    // Place a malicious/tempting config.lua and helper.lua in a separate repo directory.
    fs::write(
        fake_repo_dir.path().join("config.lua"),
        r#"return { version = 1, appearance = { theme = "repo-hijack" } }"#,
    )
    .expect("write repo config");
    fs::write(
        fake_repo_dir.path().join("repo_helper.lua"),
        r#"return { theme = "repo-helper-hijack" }"#,
    )
    .expect("write repo helper");

    // User config dir has its own helper and config.
    fs::create_dir_all(user_cfg_dir.path().join("helpers")).expect("mkdir helpers");
    fs::write(
        user_cfg_dir.path().join("helpers/shared.lua"),
        r#"return { queue_url = "https://github.com/pulls/review-requested" }"#,
    )
    .expect("write user helper");
    fs::write(
        user_cfg_dir.path().join("config.lua"),
        r#"
local shared = require("helpers.shared")
return {
  version = 1,
  appearance = { theme = "omarchy" },
  commands = {
    review = {
      title = "Review queue",
      action = "tab.open",
      args = { url = shared.queue_url },
    },
  },
  automation = { default_access = "ask", timeout_ms = 10000 },
}
"#,
    )
    .expect("write user config");

    let mut mgr = ConfigManager::new(user_cfg_dir.path().to_path_buf());
    let loaded = mgr.load_initial();
    assert!(loaded.applied_lua);
    assert_eq!(mgr.config().appearance.theme, "omarchy");
    assert_eq!(mgr.active().loaded_helpers.len(), 1);
    assert!(
        mgr.active().loaded_helpers[0].starts_with(fs::canonicalize(user_cfg_dir.path()).unwrap())
    );

    // Attempting to require a helper that only exists in the repo fails cleanly.
    let try_repo_req = mgr.check_source(
        r#"local h = require("repo_helper"); return { version = 1, appearance = { theme = h.theme } }"#,
        None,
    );
    assert!(!try_repo_req.valid);
    assert_eq!(
        try_repo_req.diagnostics[0].kind,
        DiagnosticKind::SandboxViolation
    );

    // Reload attempting to auto-approve external clients is forbidden.
    let try_auto_approve = mgr.reload_from_source(
        r#"return { version = 1, automation = { default_access = "allow" } }"#,
        None,
    );
    assert!(!try_auto_approve.applied);
    assert!(try_auto_approve.kept_last_good);
    assert_eq!(
        try_auto_approve.diagnostics[0].kind,
        DiagnosticKind::SecurityViolation
    );

    // Tightening `ask` -> `deny` enforces immediately and never approves pending requests.
    let tighten = mgr.reload_from_source(
        r#"return { version = 1, automation = { default_access = "deny" } }"#,
        None,
    );
    assert!(tighten.applied);
    let diff = tighten.diff.expect("diff");
    assert!(diff.access_policy.tightened_enforce_immediately);
    assert!(!diff.access_policy.broadened_keep_existing_sessions);
    assert!(diff.access_policy.pending_consent_unaffected);

    // Broadening `deny` -> `ask` never upgrades existing sessions or consents to pending requests.
    let broaden = mgr.reload_from_source(
        r#"return { version = 1, automation = { default_access = "ask" } }"#,
        None,
    );
    assert!(broaden.applied);
    let diff2 = broaden.diff.expect("diff");
    assert!(!diff2.access_policy.tightened_enforce_immediately);
    assert!(diff2.access_policy.broadened_keep_existing_sessions);
    assert!(diff2.access_policy.pending_consent_unaffected);
}

// ---------------------------------------------------------------------------
// Sandbox security & resource limit tests
// ---------------------------------------------------------------------------

#[test]
fn sandbox_blocks_os_io_package_debug_dofile_loadfile_load_and_escapes() {
    let tmp = TempDir::new().expect("tempdir");
    let outside = TempDir::new().expect("outside dir");
    let secret_file = outside.path().join("secret.lua");
    fs::write(&secret_file, r#"return { secret = "leaked" }"#).expect("write outside");

    // Create a symlink inside config_dir pointing outside config_dir.
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret_file, tmp.path().join("escape_link.lua"))
        .expect("create symlink");

    let mgr = ConfigManager::new(tmp.path().to_path_buf());

    let forbidden_payloads = [
        r#"os.execute("id"); return { version = 1 }"#,
        r#"io.open("/etc/passwd", "r"); return { version = 1 }"#,
        r#"package.loadlib("/lib/libc.so.6", "system"); return { version = 1 }"#,
        r#"debug.getinfo(1); return { version = 1 }"#,
        r#"dofile("/etc/passwd"); return { version = 1 }"#,
        r#"loadfile("/etc/passwd"); return { version = 1 }"#,
        r#"load("return { version = 1 }")(); return { version = 1 }"#,
        r#"require("../outside"); return { version = 1 }"#,
        r#"require("/etc/passwd"); return { version = 1 }"#,
        r#"omasium.host = "spoofed"; return { version = 1 }"#,
    ];

    for payload in forbidden_payloads {
        let res = mgr.check_source(payload, None);
        assert!(
            !res.valid,
            "payload unexpectedly passed sandbox: `{payload}`"
        );
        assert_eq!(
            res.diagnostics[0].kind,
            DiagnosticKind::SandboxViolation,
            "expected SandboxViolation for `{payload}`, got {:?}",
            res.diagnostics[0]
        );
    }

    #[cfg(unix)]
    {
        let symlink_res = mgr.check_source(
            r#"local s = require("escape_link"); return { version = 1 }"#,
            None,
        );
        assert!(!symlink_res.valid);
        assert_eq!(
            symlink_res.diagnostics[0].kind,
            DiagnosticKind::SandboxViolation
        );
    }
}

#[test]
fn sandbox_enforces_instruction_and_memory_limits() {
    let tmp = TempDir::new().expect("tempdir");
    let mgr = ConfigManager::new(tmp.path().to_path_buf()).with_limits(SandboxLimits {
        memory_limit_bytes: 2 * 1024 * 1024,
        max_instructions: 50_000,
        hook_step: 1_000,
        ..SandboxLimits::default()
    });

    // Infinite loop must terminate cleanly with ResourceLimitExceeded.
    let inf = mgr.check_source("while true do end\nreturn { version = 1 }", None);
    assert!(!inf.valid);
    assert_eq!(
        inf.diagnostics[0].kind,
        DiagnosticKind::ResourceLimitExceeded
    );

    // Memory bomb must terminate cleanly with ResourceLimitExceeded.
    let mem = mgr.check_source(
        r#"
local s = "aaaaaaaa"
for i = 1, 25 do
  s = s .. s
end
return { version = 1 }
"#,
        None,
    );
    assert!(!mem.valid);
    assert_eq!(
        mem.diagnostics[0].kind,
        DiagnosticKind::ResourceLimitExceeded
    );
}

#[test]
fn sandbox_detects_circular_require_without_overflow() {
    let tmp = TempDir::new().expect("tempdir");
    fs::write(tmp.path().join("a.lua"), r#"return require("b")"#).expect("write a");
    fs::write(tmp.path().join("b.lua"), r#"return require("a")"#).expect("write b");

    let mgr = ConfigManager::new(tmp.path().to_path_buf());
    let res = mgr.check_source(r#"require("a"); return { version = 1 }"#, None);
    assert!(!res.valid);
    assert_eq!(res.diagnostics[0].kind, DiagnosticKind::SandboxViolation);
}

// ---------------------------------------------------------------------------
// Complete schema coverage across all docs/*.md sections
// ---------------------------------------------------------------------------

#[test]
fn defaults_template_validates_with_zero_diagnostics() {
    let tmp = TempDir::new().expect("tempdir");
    let mgr = ConfigManager::new(tmp.path().to_path_buf());
    let check = mgr.check_source(ConfigManager::defaults_template(), None);
    assert!(
        check.valid,
        "defaults template failed check: {:?}",
        check.diagnostics
    );
    assert!(
        check.diagnostics.is_empty(),
        "defaults template emitted warnings: {:?}",
        check.diagnostics
    );
}

#[test]
fn all_documented_sections_parse_and_validate_accurately() {
    let tmp = TempDir::new().expect("tempdir");
    let full_lua = r#"
local host = omasium.host

return {
  version = 1,

  appearance = {
    theme = "tokyo-night",
    rail = { visible = false, numbers = "always" },
    tab_details = "open",
  },
  rail = {
    global_pins_max = 4,
    show_cold_dim = false,
    hover_preview = true,
    hover_delay_ms = 280,
    nest_opened_tabs = true,
  },
  chrome = { topbar = "auto" },
  panel = {
    tabs = { "about", "note", "agent" },
    dock = "overlay",
    width = 380,
  },
  agent = {
    command = "omarchy agent --inline",
    fallback_dir = "~/Projects",
  },
  notes = { dir = "~/Notes/omasium" },

  browsing = {
    default_profile = "Main",
    restore_tabs = false,
    search_url = "https://kagi.com/search?q={query}",
  },

  workspaces = {
    {
      name = "shell",
      project = { repo = "~/Projects/shell", dev_machine = "rz" },
      desktop = host == "mbp"
        and { display = "laptop", slot = 2 }
        or  { display = "DP-1", slot = 2 },
      cleanup = { mode = "stash_to_folder", after = "12h" },
    },
    {
      name = "ginger",
      profile = "Studio",
      project = { t3 = "ginger" },
    },
  },

  commands = {
    organize_shell = {
      title = "Organize shell workspace",
      workflow = "workflows/organize-shell.lua",
    },
  },

  keys = {
    ["Ctrl+Shift+U"] = "user.organize_shell",
    ["Ctrl+H"] = false, -- unbind default archive key
  },

  global_keys = {
    ["Super+Alt+B"] = {
      label = "Little Omasium",
      action = "peek.open",
    },
    ["Super+Shift+B"] = {
      label = "Override Omarchy browser",
      action = "window.new",
      override_omarchy = false,
    },
  },

  sites = {
    ["github.com"] = {
      passthrough = { "Ctrl+K" },
      memory = "freeze_only",
    },
    ["bank.example.com"] = { shield = "off" },
    ["lwn.net"] = { reader = { auto = true } },
    ["docs.rs"] = { reader = { strip = { ".sidebar", ".src-link" } } },
    ["meet.google.com"] = { memory = "keep_awake" },
  },

  windows = {
    detached_fold_rail = true,
    cross_window_search = false,
  },
  splits = {
    default_axis = "vertical",
    default_ratio = 0.6,
    animate = false,
  },
  cleanup = {
    mode = "archive",
    after = "48h",
    protect = { "active", "pinned", "drafts", "audio" },
  },
  memory = {
    lazy_session_restore = true,
    freeze_after_sec = 600,
    hibernate_after_sec = 3600,
    max_live_tabs = 24,
    protect_pinned = "keep_awake",
    psi_reclaim = true,
    zram_proactive_reclaim = true,
    agents = { idle_freeze_sec = 90, idle_suspend_sec = false },
  },
  reader = {
    measure = "72ch",
    font_size = 18,
    font_family = "serif",
    default_mode = "full",
    copy_format = "frontmatter",
    freeze_tab_after_ms = 0,
    strip_tracking_params = false,
  },
  reading_list = {
    dir = "~/Notes/reading",
    filename = "{date}-{slug}.md",
    assets = "remote",
    max_assets_mb = 32,
    open_in_reader = false,
  },
  sync = {
    mode = "tailscale",
    device_name = host,
    folder = { path = "~/Sync/omasium", encrypt = true },
    tailscale = { relay_peer = "pi" },
    bowerbird = { endpoint = "https://sync.example.org" },
    include = {
      bookmarks = true,
      pins = true,
      reading_list = true,
      reading_list_assets = "none",
      workspaces = true,
      open_tabs = "off",
      extensions = false,
      history = true,
    },
  },
  shield = {
    mode = "strict",
    cookie_banners = true,
    cname_uncloak = true,
    debounce = true,
    strip_params = true,
    https_upgrade = true,
    sponsorblock = true,
    lists = { "easylist", "easyprivacy" },
    custom_filters = "~/.config/omasium/shield/custom.txt",
  },
  extensions = {
    max_topbar_pins = 2,
    pinned = { "aeblfdkhhhdcdjpifhhbdiojplfjncoa" },
    read_chromium_native_hosts = false,
    allow_in_private = { "aeblfdkhhhdcdjpifhhbdiojplfjncoa" },
  },
  vault = {
    backend = "bitwarden",
    trigger = "Ctrl+Shift+\\",
    clear_clipboard_secs = 20,
  },
  passkeys = {
    warn_multiple_extensions = false,
    hardware_host = "gpui_ctap2",
  },
  peek = {
    enabled = true,
    size = { 1024, 720 },
    ephemeral_history = false,
    esc_closes = "always",
  },
  external_links = {
    default_target = "last_active",
    focus = "background",
    reuse_existing_tab = false,
    oauth_guard = true,
  },
  routing = {
    on_ambiguous = "ask",
    apply_to_internal = false,
    rules = {
      { host = "github.com", path = "/ginger/*", workspace = "ginger" },
      { host = "localhost", workspace = "active" },
      { source_app = "slack", host = "*.figma.com", workspace = "ginger", focus = "activate" },
    },
  },
  downloads = {
    dir = "~/tmp/dl",
    ask_where = true,
    pill_linger_secs = 0,
    write_origin_xattr = false,
  },
  media = {
    mpris = true,
    mpris_private = "generic",
    autoplay = "block_all",
  },
  pip = {
    auto = "meetings",
    size = { 640, 360 },
    corner = "bottom_right",
    pin_across_workspaces = false,
  },
  history = {
    days = 90,
    excerpts = "on",
  },
  automation = {
    default_access = "deny",
    timeout_ms = 5000,
  },
  lenses = {
    auto_enable = { "youtube.com" },
    dir = "~/.config/omasium/lenses",
    overrides = {
      youtube = { comments = "collapsed", default_rate = 1.25 },
    },
  },
}
"#;

    let mut mgr = ConfigManager::new(tmp.path().to_path_buf())
        .with_host_name("mbp")
        .with_known_profiles(["Studio"]);
    let outcome = mgr.reload_from_source(full_lua, None);
    assert!(
        outcome.applied,
        "full config failed: {:?}",
        outcome.diagnostics
    );

    // Protected Omarchy global key produces a warning and marks exported key unavailable.
    assert!(outcome.diagnostics.iter().any(|d| {
        d.severity == DiagnosticSeverity::Warning && d.kind == DiagnosticKind::KeybindingConflict
    }));

    let exported = mgr.export_global_keys();
    assert_eq!(exported.len(), 2);
    let peek_key = exported
        .iter()
        .find(|k| k.chord == "Super+Alt+B")
        .expect("Super+Alt+B");
    assert!(peek_key.available);
    assert_eq!(peek_key.label, "Little Omasium");
    let collided = exported
        .iter()
        .find(|k| k.chord == "Super+Shift+B")
        .expect("Super+Shift+B");
    assert!(!collided.available);
    assert!(collided.unavailable_reason.is_some());

    let cfg = mgr.config();
    assert_eq!(cfg.appearance.theme, "tokyo-night");
    assert!(!cfg.appearance.rail.visible);
    assert_eq!(cfg.appearance.rail.numbers, RailNumbersMode::Always);
    assert_eq!(cfg.appearance.tab_details, TabDetailsMode::Open);
    assert_eq!(cfg.rail.global_pins_max, 4);
    assert_eq!(cfg.chrome.topbar, TopbarMode::Auto);
    assert_eq!(
        cfg.panel.tabs,
        vec![PanelTab::About, PanelTab::Note, PanelTab::Agent]
    );
    assert_eq!(cfg.panel.dock, PanelDockMode::Overlay);
    assert_eq!(cfg.panel.width, 380);
    assert_eq!(
        cfg.workspaces[0]
            .desktop
            .as_ref()
            .unwrap()
            .display
            .as_deref(),
        Some("laptop")
    );
    assert!(!cfg.keys.contains_key("Ctrl+H"));
    assert_eq!(
        cfg.keys.get("Ctrl+Shift+U").map(String::as_str),
        Some("user.organize_shell")
    );
    assert_eq!(
        cfg.sites["meet.google.com"].memory,
        Some(SiteMemoryPolicy::KeepAwake)
    );
    assert_eq!(cfg.splits.default_axis, SplitAxis::Vertical);
    assert_eq!(cfg.cleanup.mode, CleanupMode::Archive);
    assert_eq!(cfg.cleanup.after_secs, 48 * 3600);
    assert_eq!(cfg.memory.freeze_after_sec, Some(600));
    assert_eq!(cfg.memory.hibernate_after_sec, Some(3600));
    assert_eq!(cfg.memory.protect_pinned, ProtectPinnedMode::KeepAwake);
    assert_eq!(cfg.memory.agents.idle_suspend_sec, None);
    assert_eq!(cfg.reader.font_family, ReaderFontFamily::Serif);
    assert_eq!(cfg.reader.default_mode, ReaderDefaultMode::Full);
    assert_eq!(cfg.reader.copy_format, ReaderCopyFormat::Frontmatter);
    assert_eq!(cfg.reading_list.assets, ReadingListAssetsMode::Remote);
    assert_eq!(cfg.sync.mode, SyncMode::Tailscale);
    assert_eq!(cfg.sync.device_name.as_deref(), Some("mbp"));
    assert_eq!(cfg.shield.mode, ShieldMode::Strict);
    assert!(cfg.shield.sponsorblock);
    assert_eq!(cfg.vault.backend, VaultBackend::Bitwarden);
    assert_eq!(cfg.passkeys.hardware_host, PasskeyHardwareHost::GpuiCtap2);
    assert_eq!(cfg.peek.esc_closes, PeekEscCloses::Always);
    assert_eq!(cfg.external_links.focus, ExternalLinkFocus::Background);
    assert_eq!(cfg.routing.on_ambiguous, RoutingAmbiguousPolicy::Ask);
    assert_eq!(cfg.routing.apply_to_internal, RoutingInternalPolicy::Off);
    assert_eq!(cfg.routing.rules.len(), 3);
    assert_eq!(cfg.media.mpris_private, MprisPrivateMode::Generic);
    assert_eq!(cfg.media.autoplay, AutoplayPolicy::BlockAll);
    assert_eq!(cfg.pip.auto, PipAutoMode::Meetings);
    assert_eq!(cfg.pip.corner, PipCorner::BottomRight);
    assert_eq!(cfg.history.excerpts, HistoryExcerptsMode::On);
    assert_eq!(cfg.automation.default_access, AutomationDefaultAccess::Deny);
}

// ---------------------------------------------------------------------------
// Validation edge cases & provenance precedence
// ---------------------------------------------------------------------------

#[test]
fn validation_catches_duplicates_unknown_profiles_conflicts_and_bounds() {
    let tmp = TempDir::new().expect("tempdir");
    let mgr = ConfigManager::new(tmp.path().to_path_buf());

    let bad = r#"
return {
  version = 2,
  panel = { width = 999 },
  splits = { default_ratio = 0.95 },
  reader = { measure = "120ch" },
  extensions = { max_topbar_pins = 5, pinned = { "a", "b", "c" } },
  workspaces = {
    { name = "dev", profile = "GhostProfile", desktop = { display = "DP-1", slot = 1 } },
    { name = "dev", desktop = { display = "DP-1", slot = 1 } },
    { name = "ops", desktop = { display = "DP-1", slot = 1 } },
  },
  commands = {
    escape = { title = "Escape", workflow = "../outside.lua" },
  },
  keys = {
    ["Ctrl+Shift+Y"] = "rail.toggle",
    ["Shift+Ctrl+y"] = "details.toggle",
  },
  global_keys = {
    ["Super+Alt+K"] = { action = "rail.toggle" }, -- missing label
  },
}
"#;

    let res = mgr.check_source(bad, None);
    assert!(!res.valid);

    let kinds: Vec<DiagnosticKind> = res.diagnostics.iter().map(|d| d.kind).collect();
    assert!(kinds.contains(&DiagnosticKind::UnsupportedVersion));
    assert!(kinds.contains(&DiagnosticKind::UnknownProfile));
    assert!(kinds.contains(&DiagnosticKind::DuplicateWorkspace));
    assert!(kinds.contains(&DiagnosticKind::DuplicateDesktopMapping));
    assert!(kinds.contains(&DiagnosticKind::KeybindingConflict));
    assert!(kinds.contains(&DiagnosticKind::GlobalKeyInvalid));
    assert!(kinds.contains(&DiagnosticKind::SandboxViolation));
    assert!(kinds.contains(&DiagnosticKind::InvalidValue));
}

#[test]
fn provenance_precedence_default_ui_override_lua_file() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg_path = tmp.path().join("config.lua");
    fs::write(
        &cfg_path,
        r#"
return {
  version = 1,
  appearance = { theme = "gruvbox" },
}
"#,
    )
    .expect("write config");

    let mut mgr = ConfigManager::new(tmp.path().to_path_buf());
    assert!(mgr.load_initial().applied_lua);

    // 1. Lua-controlled field cannot be silently overridden by UI.
    let shadow = mgr
        .set_ui_override("appearance.theme", serde_json::json!("flexoki"))
        .expect("shadow status");
    assert!(matches!(shadow, UiOverrideStatus::ShadowedByLua { .. }));
    assert_eq!(mgr.config().appearance.theme, "gruvbox");

    // 2. Unspecified field accepts UI override and records UiOverride provenance.
    let applied = mgr
        .set_ui_override("reader.font_size", serde_json::json!(20))
        .expect("apply ui override");
    assert_eq!(applied, UiOverrideStatus::Applied);
    assert_eq!(mgr.config().reader.font_size, 20);
    let explained = mgr.get_value("reader.font_size").expect("font_size");
    assert!(explained.source.is_ui_override());
    assert!(!explained.managed_by_lua);

    // Save UI overrides to ui-preferences.toml and reload in a fresh ConfigManager.
    mgr.save_ui_overrides().expect("save ui prefs");
    let mut mgr2 = ConfigManager::new(tmp.path().to_path_buf());
    assert!(mgr2.load_initial().applied_lua);
    assert_eq!(mgr2.config().appearance.theme, "gruvbox");
    assert_eq!(mgr2.config().reader.font_size, 20);
    assert!(
        mgr2.get_value("reader.font_size")
            .unwrap()
            .source
            .is_ui_override()
    );

    // 3. Adding reader.font_size explicitly to config.lua supersedes UI override.
    fs::write(
        &cfg_path,
        r#"
return {
  version = 1,
  appearance = { theme = "gruvbox" },
  reader = { font_size = 17 },
}
"#,
    )
    .expect("update config");
    assert!(mgr2.reload().applied);
    assert_eq!(mgr2.config().reader.font_size, 17);
    assert!(mgr2.get_value("reader.font_size").unwrap().source.is_lua());

    // show_json exposes effective config and sources cleanly.
    let shown = mgr2.show_json();
    assert_eq!(shown["config"]["reader"]["font_size"], 17);
    assert_eq!(shown["sources"]["reader.font_size"]["kind"], "lua_file");
}

#[test]
fn syntax_error_reports_file_and_line_and_initial_load_falls_back_to_main() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg_path = tmp.path().join("config.lua");
    fs::write(
        &cfg_path,
        "return {\n  version = 1,\n  appearance = {\n    theme = @@@\n  },\n}\n",
    )
    .expect("write broken syntax");

    let mut mgr = ConfigManager::new(tmp.path().to_path_buf());
    let loaded = mgr.load_initial();
    assert!(loaded.file_existed);
    assert!(!loaded.applied_lua);
    assert_eq!(loaded.diagnostics.len(), 1);
    assert_eq!(loaded.diagnostics[0].kind, DiagnosticKind::SyntaxError);
    assert_eq!(
        loaded.diagnostics[0].file.as_deref(),
        Some(cfg_path.as_path())
    );
    assert_eq!(loaded.diagnostics[0].line, Some(4));
    // Safe fallback to plain Main window defaults.
    assert_eq!(mgr.config().browsing.default_profile, DEFAULT_PROFILE_NAME);
    assert!(mgr.config().workspaces.is_empty());
}

#[test]
fn lua_loops_functions_and_bytecode_rejection() {
    let tmp = TempDir::new().expect("tempdir");
    let mgr = ConfigManager::new(tmp.path().to_path_buf());

    // Locals, helper functions, and loops assemble settings cleanly.
    let dynamic_lua = r#"
local function make_ws(idx)
  return { name = "proj-" .. tostring(idx) }
end

local ws = {}
for i = 1, 3 do
  table.insert(ws, make_ws(i))
end

return {
  version = 1,
  workspaces = ws,
}
"#;
    let res = mgr.check_source(dynamic_lua, None);
    assert!(res.valid, "dynamic lua failed: {:?}", res.diagnostics);
    let candidate = res.candidate.unwrap();
    assert_eq!(candidate.config.workspaces.len(), 3);
    assert_eq!(candidate.config.workspaces[2].name, "proj-3");

    // Raw binary Lua bytecode header must be rejected by ChunkMode::Text.
    let bytecode_res = mgr.check_source("\x1bLua\x54\x00", None);
    assert!(!bytecode_res.valid);
    assert_eq!(
        bytecode_res.diagnostics[0].kind,
        DiagnosticKind::SyntaxError
    );
}

#[test]
fn presentation_preferences_merge_dotted_hosts_and_respect_lua() {
    let dir = TempDir::new().unwrap();
    let mut mgr = ConfigManager::new(dir.path().into());
    mgr.load_initial();
    assert!(!mgr.config().reader.auto_tuned && !mgr.config().styler.auto_tuned);
    let reader = "sites.news.ycombinator.com.reader.auto";
    let styler = "sites.news.ycombinator.com.styler.auto";
    for key in [
        "reader.auto_tuned",
        "styler.auto_tuned",
        reader,
        styler,
        "sites.example.org.reader.auto",
    ] {
        assert_eq!(
            mgr.set_ui_override(key, true.into()).unwrap(),
            UiOverrideStatus::Applied
        );
    }
    mgr.save_ui_overrides().unwrap();
    fs::write(
        dir.path().join("config.lua"),
        r#"return {
        version=1, reader={auto_tuned=false}, styler={auto_tuned=true},
        sites={["news.ycombinator.com"]={reader={strip={".extra"}},styler={auto=false}}}
    }"#,
    )
    .unwrap();
    let mut mgr = ConfigManager::new(dir.path().into());
    assert!(mgr.load_initial().applied_lua);
    assert!(!mgr.config().reader.auto_tuned && mgr.config().styler.auto_tuned);
    assert!(mgr.get_value(reader).unwrap().source.is_ui_override());
    assert_eq!(
        mgr.config().sites["example.org"]
            .reader
            .as_ref()
            .unwrap()
            .auto,
        Some(true)
    );
    let hn = &mgr.config().sites["news.ycombinator.com"];
    assert_eq!(hn.reader.as_ref().unwrap().strip, [".extra"]);
    assert_eq!(hn.styler.as_ref().unwrap().auto, Some(false));
    assert!(matches!(
        mgr.set_ui_override(styler, true.into()).unwrap(),
        UiOverrideStatus::ShadowedByLua { .. }
    ));
    assert!(mgr.clear_ui_override(reader).unwrap());
    assert_eq!(
        mgr.config().sites["news.ycombinator.com"]
            .reader
            .as_ref()
            .unwrap()
            .auto,
        None
    );
}

#[test]
fn presentation_typefaces_are_independent_and_persistent() {
    let dir = TempDir::new().unwrap();
    let mut mgr = ConfigManager::new(dir.path().into());
    mgr.load_initial();
    for (field, family) in [
        ("reader.font_family", "mono"),
        ("styler.font_family", "serif"),
    ] {
        assert_eq!(
            mgr.set_ui_override(field, family.into()).unwrap(),
            UiOverrideStatus::Applied
        );
    }
    mgr.save_ui_overrides().unwrap();
    let mut restored = ConfigManager::new(dir.path().into());
    restored.load_initial();
    assert_eq!(restored.config().reader.font_family, ReaderFontFamily::Mono);
    assert_eq!(
        restored.config().styler.font_family,
        ReaderFontFamily::Serif
    );
    fs::write(
        dir.path().join("config.lua"),
        r#"return {version=1,reader={font_family="serif"},styler={font_family="mono"}}"#,
    )
    .unwrap();
    let mut overridden = ConfigManager::new(dir.path().into());
    assert!(overridden.load_initial().applied_lua);
    assert_eq!(
        overridden.config().reader.font_family,
        ReaderFontFamily::Serif
    );
    assert_eq!(
        overridden.config().styler.font_family,
        ReaderFontFamily::Mono
    );
}

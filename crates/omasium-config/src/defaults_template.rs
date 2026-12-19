//! Commented starter Lua configuration emitted by `omasium config defaults`.

/// Returns a valid, commented Lua configuration matching all built-in defaults.
///
/// Verified by unit tests to parse and pass `ConfigManager::check_source` with
/// zero errors and zero warnings.
#[must_use]
pub const fn default_config_template() -> &'static str {
    r#"-- ~/.config/omasium/config.lua
-- No file is required; omit any section to keep Omasium's built-in defaults.
-- Read-only helpers available: omasium.host, omasium.config_dir, omasium.version

return {
  version = 1,

  appearance = {
    theme = "omarchy",
    rail = { visible = true, numbers = "hold_ctrl" },
    tab_details = "closed",
  },

  rail = {
    global_pins_max = 6,
    show_cold_dim = true,
    hover_preview = true,
    hover_delay_ms = 240,
    nest_opened_tabs = false,
  },

  chrome = {
    topbar = "always", -- "always" | "auto"
  },

  panel = {
    tabs = { "about", "note", "read", "saved", "agent" },
    dock = "auto", -- "auto" | "overlay"
    width = 300,   -- 280..520 px
  },

  agent = {
    command = "omarchy agent --inline",
    fallback_dir = "~/Work",
  },

  notes = {
    dir = "~/.local/share/omasium/notes",
  },

  browsing = {
    default_profile = "Main",
    restore_tabs = true,
    search_url = "https://duckduckgo.com/?q={query}",
  },

  workspaces = {},

  commands = {},

  keys = {
    ["Ctrl+Shift+B"] = "rail.toggle",
    ["Ctrl+Shift+."] = "details.toggle",
    ["Ctrl+Shift+J"] = "workspace.switcher",
  },

  global_keys = {},

  sites = {},

  windows = {
    detached_fold_rail = true,
    cross_window_search = true,
  },

  splits = {
    default_axis = "horizontal", -- "horizontal" | "vertical"
    default_ratio = 0.5,         -- 0.25..0.75
    animate = true,
  },

  cleanup = {
    mode = "off", -- "off" | "stash_to_folder" | "archive"
    after = "24h",
    protect = { "active", "pinned", "drafts", "audio", "downloads", "loans", "splits" },
  },

  memory = {
    lazy_session_restore = true,
    freeze_after_sec = 300,
    hibernate_after_sec = false,
    max_live_tabs = 16,
    protect_pinned = "freeze_only", -- "freeze_only" | "keep_awake" | "none"
    psi_reclaim = true,
    zram_proactive_reclaim = false,
    agents = { idle_freeze_sec = 120, idle_suspend_sec = 900 },
  },

  -- Opt in with reader.auto_tuned or styler.auto_tuned on Wikipedia, Hacker News and supported news sites.
  styler = {}, -- font_family = "sans" | "serif" | "mono"
  reader = {
    measure = "68ch",              -- "56ch".."84ch"
    font_size = 16,
    font_family = "sans",          -- "sans" | "serif" | "mono"
    default_mode = "article",      -- "article" | "full"
    copy_format = "source_header", -- "source_header" | "frontmatter" | "body"
    freeze_tab_after_ms = 5000,
    strip_tracking_params = true,
  },

  reading_list = {
    dir = "~/.local/share/omasium/reading-list",
    filename = "{date}-{slug}.md",
    assets = "local", -- "local" | "remote" | "none"
    max_assets_mb = 16,
    open_in_reader = true,
  },

  sync = {
    mode = "off", -- "off" | "folder" | "tailscale" | "bowerbird"
    folder = { path = "~/Sync/omasium", encrypt = false },
    bowerbird = { endpoint = "https://sync.bowerbird.si" },
    include = {
      bookmarks = true,
      pins = true,
      reading_list = true,
      reading_list_assets = "local",
      workspaces = true,
      open_tabs = "device_list",
      extensions = true,
      history = false,
    },
  },

  shield = {
    mode = "standard", -- "off" | "standard" | "strict"
    cookie_banners = true,
    cname_uncloak = true,
    debounce = true,
    strip_params = true,
    https_upgrade = true,
    sponsorblock = false,
    lists = {
      "easylist",
      "easyprivacy",
      "ublock-filters",
      "ublock-quick-fixes",
      "brave-unbreak",
      "fanboy-cookie",
    },
    custom_filters = "~/.config/omasium/shield/custom-filters.txt",
  },

  extensions = {
    max_topbar_pins = 2,
    pinned = {},
    read_chromium_native_hosts = true,
    allow_in_private = {},
  },

  vault = {
    backend = "off", -- "off" | "1password" | "bitwarden" | "keepassxc" | "pass" | "gopass"
    trigger = "Ctrl+Shift+\\",
    clear_clipboard_secs = 30,
  },

  passkeys = {
    warn_multiple_extensions = true,
    hardware_host = "chrome_popup", -- "chrome_popup" | "gpui_ctap2"
  },

  peek = {
    enabled = true,
    size = { 960, 680 },
    ephemeral_history = true,
    esc_closes = "when_clean", -- "when_clean" | "always" | "never"
  },

  external_links = {
    default_target = "last_active",
    focus = "activate", -- "activate" | "background"
    reuse_existing_tab = true,
    oauth_guard = true,
  },

  routing = {
    on_ambiguous = "last_active", -- "last_active" | "ask"
    apply_to_internal = "hint",   -- false | "hint"
    rules = {},
  },

  downloads = {
    dir = "~/Downloads",
    ask_where = false,
    pill_linger_secs = 15,
    write_origin_xattr = true,
  },

  media = {
    mpris = true,
    mpris_private = "hide",     -- "hide" | "generic"
    autoplay = "block_audible", -- "allow" | "block_audible" | "block_all"
  },

  pip = {
    auto = "off", -- "off" | "meetings" | "media"
    size = { 600, 338 },
    corner = "top_right",
    pin_across_workspaces = true,
  },

  history = {
    days = 30,
    excerpts = "opt_in", -- "off" | "opt_in" | "on"
  },

  automation = {
    default_access = "ask", -- "ask" | "deny"
    timeout_ms = 10000,
  },

  lenses = {
    auto_enable = {},
    dir = "~/.config/omasium/lenses",
    overrides = {},
  },
}
"#
}

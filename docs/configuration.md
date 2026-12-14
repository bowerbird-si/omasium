# Configuring omasium in Lua

[Feature tree](features.md) · [CLI design](cli.md) · [Product plan](plan.md) · [Implementation plan](implementation.md)

**Lua is the primary configuration format.** The proposed entry point is `$XDG_CONFIG_HOME/omasium/config.lua`, normally `~/.config/omasium/config.lua`. No file is required. With no configuration, omasium follows the desktop theme, opens a plain Main window and waits for you to opt into workspaces or external control.

This is a design example. It does not install a configuration or change the desktop.

## Example

The file returns a Lua table. It can use locals, functions and loops to assemble settings. This example keeps the shell repo on Main, assigns Studio to ginger and adds a review queue command. It assumes Studio has already been created.

```lua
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
```

The example binds Ctrl+Shift+Y only for this user. The built-in map stays available for any key omitted here. Removing the entire `workspaces` table leaves ordinary browsing, the keyboard map and the review command usable.

## Configuration model

- **Settings.** Start with built-in defaults. Apply desktop theme and font values, then explicit user settings. Merge named settings by key. A supplied list replaces its default list. Site rules apply only on matching hosts. Keep the actual profile attached to each open tab.
- **Desktop appearance.** With `theme = "omarchy"`, the Rust adapter reads mode and colors from the active `theme/colors.toml`, then focus, selection, spacing and type scale from `theme/shell.toml`. Merge the user’s `~/.config/omarchy/shell.toml` over the theme. Follow fontconfig for monospace and Hyprland for rounding. A missing optional value falls back to the palette or a built-in default. Reopen files after a theme swap and redraw GPUI without reloading pages. Keep the last valid theme on malformed input. A site may follow the preferred light or dark scheme or choose its own colors.
- **Workspace links.** Grouping, project association, desktop mapping and profile assignment are independent fields. Omitting `profile` inherits Main in this example. An unknown explicit profile produces a diagnostic. Never silently open the site under another account.
- **Commands.** Prefix user-defined names with `user.` in the shared action catalog. A key, palette entry or `omasium call user.review_queue` invokes the same action. Registering a command cannot broaden its caller's access. For a [multi-step workflow](cli.md#when-a-command-is-missing), supply a `workflow` path relative to the user configuration directory instead of `action` and `args`. Load the program only when invoked.
- **Bindings.** Declare browser shortcuts in `keys` and optional desktop shortcuts in `global_keys` in the same file. Each global entry needs a label and an action ID. An opt-in Hyprland integration reads only the validated global binding data and registers labels for Which Key. The compositor never evaluates browser configuration. Keep existing Omarchy bindings unless the user chooses to change them.
- **Preferences and state.** User-authored Lua stays intact. The UI shows which values come from the file and directs edits there. Persist UI preferences for unspecified fields separately, below explicit Lua settings in precedence. Tabs, history, cookies, approval decisions and live session handles belong outside the config file.
- **Loading.** Accept local helpers from the user's omasium configuration directory. Do not discover Lua in the current repository, downloads or pages. Evaluate configuration with bounded resources and no shell, native module, network or browser access. Loading settings builds a candidate configuration and performs no tab actions.
- **Permissions.** `default_access = "ask"` prompts before connecting an external client. An approved site starts with look-only access. Settings can narrow access or disable a connection. Approval, private hand-off and broader development access remain explicit user decisions.

## CLI and reload

| Proposed command | Effect |
| --- | --- |
| `omasium config path` | Print the active configuration path. |
| `omasium config defaults` | Print a valid, commented Lua starting point to stdout. |
| `omasium config check` | Validate Lua, schema version, types, action IDs, profile references and duplicate workspace mappings without applying changes. Report binding conflicts. |
| `omasium config show --json` | Show effective settings and their sources as data, excluding private values. |
| `omasium config get browsing.default_profile` | Explain where one value came from. |
| `omasium config reload` | Validate the entire candidate and apply it in one step. The palette offers the same action. |
| `omasium keys --json` | List effective bindings, including site exceptions and any unavailable global bindings. |

A failed reload reports the source file, line when available, field and reason. Keep the last working settings. On a first launch with errors, offer a plain Main window and identify invalid mappings before opening any mapped destination. A reload must preserve tabs, current profiles, drafts and active focus. Enforce tighter access rules immediately. Broader rules never silently upgrade existing sessions.

## Acceptance checks

1. Start without a file. Open and restore ordinary tabs on Main without creating a workspace.
2. Load the example. Reading and shell share Main. New ginger tabs use Studio. The review queue command works from the palette, keybinding and authorized CLI.
3. Change ginger's profile, reload and verify its open tabs retain Studio while new tabs use the new selection.
4. Introduce a misspelled field or unknown action. Check the diagnostic and confirm the previous bindings still work.
5. Start from a repository containing its own Lua file. Only the user's chosen configuration loads. Verify that reload cannot consent to a pending client request.
6. Switch between Gruvbox, Tokyo Night and Flexoki Light with the dropdown open. Change text size, font and rounding. Verify that focus, tab identity and drafts survive. Test a user spacing override, a malformed theme and recovery after replacement.

# Omarchy-first browser: brief

Working name: none yet (propose some). Status: planning and HTML UI mockups only. No browser code yet.

## The idea

The browser stops being its own desktop. Omarchy already has the window manager (Hyprland), launcher,
bar, theme system and keybindings; today's browsers rebuild all of that inside one window. An
Omarchy-first browser hands that back and does two things well: render the web, and make it usable
by both the human and their AI agents.

## Pillars

1. **Thin and part of the desktop**
   - C++ / Qt Quick with Qt WebEngine (Chromium), like Omarchy's own apps (Omacut, Hype, Omawrite):
     passkeys and Chrome extensions from day one.
   - Takes colours, fonts and light/dark from the current Omarchy theme (colors.toml), live.
   - Tabs in a narrow vertical rail that can hide; the address bar is a popup command palette
     (like Omarchy's launcher), not a permanent toolbar.
   - Tabs are visible to the desktop: the Omarchy launcher searches them, the overview shows them,
     "pop out" makes a real Hyprland window that tiles, floats or moves to another workspace.
   - Super-based keybindings in Omarchy's style, listed in Which Key, rebound in one Lua file.
2. **Workspaces are projects, not tab sets**
   - A workspace is tied to a git repo, a T3 project or a dev box (rz, pi): its PRs, task tracker,
     deploys and staging URL, signed in with the right account.
   - Hyprland workspace N can map to a browser workspace; profiles follow the workspace.
3. **Agents are first-class users, with visible boundaries**
   - Local agent API (MCP + a CLI, working name `ob`): `ob tabs`, `ob open`, `ob read <tab>`
     (clean markdown + accessibility tree), `ob click`, `ob fill`. Usable by Claude, Codex, Grok,
     T3 sessions on other machines.
   - Agent tabs are separate and labelled in the rail; watch, take over, or kill.
   - Per-agent, per-site permissions; read-only by default; each agent gets an empty profile and
     never sees your logged-in tabs unless you lend one ("lend this tab for 10 minutes").
   - Human hand-off for captchas, payments, passkeys and 2FA: the agent pauses, a notification asks
     you, you do that step, it continues.
   - A bar chip shows which agents are browsing and where (working ▸, waiting on you ⏸, problem ●),
     matching the existing tailnet chip.
4. **History as local, searchable memory** — pages read by you and your agents, queryable by agents
   within the same permission model.
5. **Left out on purpose** — no built-in AI chat sidebar (agents already live in the terminal, T3
   and Omarchy's AI console; the browser gives them hands), no built-in sync, password manager or
   news feed.

## Context

- Target: Omarchy 4.6 (Hyprland, Quickshell-based Omarchy shell with bar plugins), x86_64 and
  aarch64 (Asahi, 16K pages). Default theme in use: Gruvbox (dark), with a light day theme.
- Prior art to learn from: Zen and Vivaldi (workspaces, vertical tabs), Arc, Helium (lean
  ungoogled-chromium), qutebrowser and Nyxt (keyboard-first), Playwright and browser MCP servers.

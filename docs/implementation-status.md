# Omasium v0.5.3

[2 January 2027](https://github.com/bowerbird-si/omasium/releases/tag/v0.5.3) · [Roadmap and acceptance criteria](implementation-roadmap.md) · [Media plan](media-playback-plan.md) · [Phone sign-in](auth-extensions.md#42-phone-and-security-key-sign-in)

Omasium remembers the optional video engine on Arch and portable upgrades. Use **Ctrl+K** and type `>Check for updates` for a manual version check or `>Open Omasium releases` for downloads. Agent approvals, scoped snapshots and session recovery arrived in v0.3.0. A warm launch forwards work to the running browser. Quit it before starting a different build. Keep the executable, helper, clients and CEF resources from the same archive together. Back up your profile before trying a new release. Wait until your current work is saved to quit the older browser.

## Updates and profile rollback

**Update ready** appears when the installed browser executable changes. Omasium checks local files every 30 seconds. Network release checks still run only on request. The project separately monitors new releases of the optional Magnetite engine each day. Engine updates require review, pinned hashes and playback checks.

Before an update, save unsent forms and finish downloads. Choose **Ctrl+K** and type `>Quit and keep all windows`, then confirm. Reopen Omasium to use the installed build. Closing individual windows removes them from the current session. When automatic tab restore is off, use **Recover Windows** to open saved windows explicitly.

Before the first normal launch of a new version or a changed bundled runtime, the browser copies the closed data directory to a private sibling directory, usually `~/.local/share/omasium-backups`. Existing profiles without a build marker get an initial backup. The three newest automatic copies are retained. The first launch can take longer and needs enough disk space for a copy. If the backup fails, resolve the reported problem before retrying or use `omasium --safe-mode` for a temporary window.

The backup contains the session database and the standard Chromium profile, including sensitive site data. Protect this directory like the profile. External data directories, OS keyrings, configuration, downloads outside the profile, symlinks, sockets and disposable engine caches are excluded. Backups can retain data removed later from the live profile. Manual and undo backups remain until you remove them.

With the browser closed, use `omasium --backup-profile` for an additional copy and `omasium --list-backups` to see IDs and versions. To roll back, run `omasium --restore-backup=ID` using the current executable and an ID from before the upgrade. Omasium checks the staged database and atomically exchanges directories. It retains the displaced profile under an `undo-` ID. Restored clients need new agent approvals. Use a matching earlier package and runtime before opening an older profile. For a managed portable upgrade, run the new extracted release's `scripts/install-user --rollback` after restoring the matching profile. This checks the retained bundle and switches only the local launchers. For a system installation use the distribution package manager and a previously verified package.

## Tab icons, moves and site data

The rail caches up to 1,024 small PNG icons in `$XDG_CACHE_HOME/omasium/favicons` or `~/.cache/omasium/favicons`. Existing cold tabs need one visit on v0.4.2 to acquire an icon. Restoring an icon does not load the site. Icons are keyed by ordinary profile and origin. Private tabs never write their icons to this cache.

Drag an ordinary unpinned tab to **Move to Window** near the bottom of the rail. These targets work even when Wayland keeps pointer input in the source window. A drop into another window's rail also works when the compositor delivers it. Use **Ctrl+K** and type `>Undo tab move` for the latest move or reorder. Undo requires the tab and original workspace to be available. Moving the last tab out of a window closes it. Undo can detach the tab into a new window if the destination has another tab. The move history lasts for the current process.

Open **Page details** with **Ctrl+Shift+D**. Check the origin and profile, choose one action, read its consequences, then confirm. Cancel with Esc. A page or profile change invalidates the preview. Clearing cookies can sign you out, including on related subdomains. Clearing persistent storage removes local storage, IndexedDB, file-system data, service workers and storage buckets. Clearing Cache Storage also forgets the site icon and leaves the shared HTTP cache alone. Reload to reflect changes. Open pages can recreate site data.

## Let a local agent keep working

An external client requests access once. The request returns `pending_decision`. Choose **Approve session** for access until browser exit or **Always allow** (`Alt+A`) to remember the client. Retry the original command after approval. Repeated requests while the sheet is open reuse that decision. The broker never replays a pending click or form submission.

```sh
omasium-ctl --json call supervision.request_grant --auth-kind external --client-id example-agent --args '{"requested_action":"tab.open"}'
omasium-ctl --json call supervision.status --auth-kind external --client-id example-agent
omasium-ctl --json call tab.list --auth-kind external --client-id example-agent
```

- The client name, executable path, SHA-256 of the executable and browser profile must match. Updating the client or moving it requires approval again. CLI and MCP are separate clients. Generic socket clients get connection-only approval.
- This is shared local access. Other processes under your user account that run the same client binary with the same client name can reuse the grant in that profile. Use **Always allow** only on a trusted account. Approval covers ordinary tabs across sites, including signed-in pages in that profile.
- The allowed actions are `tab.list`, `tab.open`, `tab.activate`, `tab.close`, `tab.navigate`, `tab.reload`, `tab.back`, `tab.forward`, `page.snapshot`, `page.click`, `page.fill`, `page.press`, `page.wait` and `page.extract_markdown`. External navigation and page control require regular HTTP(S) pages. Access excludes Private tabs, vault, notes, passkeys, scripts, screenshots and owner controls.
- **Take Over** pauses the client. **Hand Back** resumes it. **Disconnect** revokes its approval. Use **Ctrl+K** and type `>Review agent approvals` or `>Disconnect all external sessions` to clear all saved and temporary permissions across profiles.
- **Organize tabs and folders (separate grant):** To let a local agent group ordinary tabs into rail folders without granting page reads/clicks, request `supervision.request_grant` with `--args '{"scope":"organize"}'`. Existing browsing approvals (`Approve session` / `Always allow`) never silently grant organize actions, and organize approvals never grant page access, `tab.open`/`tab.close`, `folder.delete`, notes, vault, cookies, or Private windows. With an organize approval, external clients can call `organization.snapshot`, `tab.list` (reporting `workspace_id`, `workspace_name`, `folder_id` and `pin_id`; `workspace_id` is `null` for the default `Main` workspace window), `folder.create`, `folder.rename`, `folder.move`, `folder.reorder`, `folder.toggle`, `tab.move` (into a folder or `null` to ungroup — cross-window moves stay owner-only), `tab.reorder`, `organization.apply` (supporting `--dry-run` scratch preview and intra-batch folder `ref`s), and own-batch-only `organization.undo`. Moving a tab preserves its live view without reloading, and folders + membership survive restarts.
- **Esc** dismisses an unanswered request and returns focus to the page. A successful foreground owner tab switch cancels a pending request. A background open or failed navigation leaves it alone. Replacing the approval sheet with the address bar also cancels the request.

The first pending response includes `decision_id` and `error.details` with `client_id`, `window_id`, `can_remember` and `status_action`. Pass `--window` with that ID if you switch windows. External `supervision.status` shows only the calling client's approval in that window and profile. Look for `approved`, `paused`, `pending_decision`, `requested_action`, `scope`, `granted_actions` and `next_step`. The scope is `none`, `connection`, `session` or `always`. A paused grant retains its scope while its allowed action list is empty.

For a workflow that pauses for the owner, use a bounded, read-only wait. Supply the original window ID if the workflow targets a particular window.

```sh
omasium-ctl --json call supervision.status --auth-kind external --client-id example-agent --args '{"wait_ms":15000}' --timeout-ms 18000
```

The same `wait_ms` argument is available in MCP. The maximum wait is 60 seconds. While approval is pending, the owner has taken over, or a private step is active, only status is retried. A deadline can return a still-paused status or a private-step denial. Recheck `approved`, `handoff_state`, the target and document, then request a new snapshot. Never assume a previous submission failed. A rejection, grant revocation or profile change requires a new decision about how to proceed.

## Move a live tab with the CLI or MCP

In an owner session, take the stable IDs from `tab.list`. These examples move a tab back to an existing browser window. The optional source and document guards stop a stale command before the move.

```sh
omasium-ctl --json call tab.detach --auth-kind owner --tab "$tab"
omasium-ctl --json call tab.attach --auth-kind owner --tab "$tab" --window "$destination"
```

With a destination in `--args`, `--window` guards the source. For MCP, call `tab.attach` with these arguments.

```json
{
  "tab_id": "<tab>",
  "target": { "window_id": "<source>" },
  "window_id": "<destination>",
  "mode": "split",
  "axis": "vertical",
  "ratio": 0.6
}
```

Omit `mode`, `axis` and `ratio` to attach as an ordinary tab. Use `tab.move` with a single destination window or folder, and `tab.reorder` with a zero-based index. Splits support `tab.split`, `tab.focus_pane`, `tab.swap_panes`, `tab.flip_split`, `tab.split_ratio` and `tab.unsplit`. The live browser keeps window transfers owner-only, and a Private Step pauses all these calls. Live `--dry-run` previews are supported for `organization.apply` (without mutating live state); other live `--dry-run` calls return `dry_run_unavailable` without executing the action.

## Find a form on a long page

Use the tab ID from `tab.list` as `$tab`. Start with a CSS root such as `main` to skip the sidebar. Omit `selector` to inspect the full document. The root and its descendants are included when they have snapshot entries.

```sh
omasium-ctl --json call page.snapshot --auth-kind external --client-id example-agent --tab "$tab" --args '{"selector":"main","limit":100,"offset":0}'
```

The response includes `node_count`, `total_nodes`, `has_more`, `truncated`, `truncation_reason` and `next_offset`. A page with additional rows has `truncated=true` and `truncation_reason="node_limit"`. A final page has `truncated=false` and a null continuation. The default page size is 240 visible nodes. The accepted range is 1–500. When `has_more` is true, use `next_offset` as the next `offset` with the same selector. The first line of compact text includes the continuation hint when there are more nodes, even if a terminal clips later rows. Each call reads the current document, so start again if the list changes while paging.

For the next call set `$revision` to the snapshot's `document_revision`. This example assumes the snapshot identified the intended button as `@e4`.

```sh
omasium-ctl --json call page.click --auth-kind external --client-id example-agent --tab "$tab" --document "$revision" --args '{"ref":"@e4"}'
```

References follow the same element across CLI calls, insertions, scrolls and scoped snapshots. If a framework replaces the node, `stale_snapshot_ref` tells you to take a new snapshot. After navigation always refresh the snapshot and revision. A role/name or CSS locator can find a fresh control. Two visible matches remain ambiguous. Clicks and fills scroll clipped controls into view, wait for layout and check what would receive the input. Reading a snapshot leaves keyboard focus alone.

The local automation test uses a hidden duplicate, 340 sidebar links, a nested scrolling form and an address bar focus change. The approval test exercises separate CLI and MCP clients, revocation and human pointer and keyboard input. Both run in private Wayland sessions with disposable profiles.

## Edit a multi-select draft

Take a scoped snapshot of the editor and record its current selections. A combobox can expose `expanded`, `controls`, `active_descendant`, `multiselectable`, `selected_items` and `selected_count`. Option rows expose `selected`. The current suggestion is separate from the selected items. If the popup renders outside the form, inspect the listbox directly using its ID from `controls`.

The following example assumes a local widget named Hostnames. Use the tab and revision from its snapshot. The final fill clears the draft inside the input. Take a new snapshot before proceeding.

```sh
widget_call() {
  omasium-ctl --json call "$1" --auth-kind external --client-id example-agent \
    --tab "$tab" --document "$revision" --args "$2"
}
widget_call page.snapshot '{"selector":"#hosts"}'
widget_call page.fill '{"role":"combobox","name":"Hostnames","value":"draft.example.test"}'
widget_call page.press '{"role":"combobox","name":"Hostnames","expanded":false,"key":"ArrowDown"}'
widget_call page.snapshot '{"selector":"#hosts"}'
widget_call page.fill '{"role":"combobox","name":"Hostnames","value":""}'
widget_call page.snapshot '{"selector":"#hosts"}'
```

- Chromium delivers text through its editing system. To protect a detected multi-select, `page.press` returns `selection_at_risk` for Escape, and for Backspace or Delete when the draft is empty. Pressing Tab moves focus and may trigger site-specific blur behavior.
- `input_not_confirmed` means the browser sent text once and could not confirm the requested value. `selection_changed` means the widget changed the observed selection during editing. Stop and inspect the form before retrying or saving. The broker never replays input or attempts a rollback.
- Detection depends on visible chip labels, removal controls and accessibility attributes. A summary contains up to 16 distinct labels of 120 characters each. Check `selected_items_truncated` and inspect the scoped option rows when the summary is incomplete. Custom widgets can omit selection information or change it asynchronously. Verify the original values before saving.
- Lua workflows can use `page:snapshot({selector="#hosts", limit=100, offset=0})` with the same node state and continuation fields.

## Sign-in popups

When a site opens a sign-in popup, Omasium shows it in a separate tab in the same profile. Leave the original tab open. Chromium keeps the original navigation and applies the site's opener policy. When the popup sends its reply and closes, focus returns to the site. Temporary sign-in popups are excluded from the session snapshot, browsing history and the reopen stack.

If an older build replaced Claude with a blank Google page, quit and relaunch the updated browser. Open [Claude sign-in](https://claude.ai/login) and choose **Continue with Google** again. Reloading the blank page cannot recreate the opener.

The signed-out check reached Google's identifier screen with Claude still open. The local test uses a cross-site frame, a popup, a return message and script-initiated close. It runs without a Google account.

## Phone sign-in and playback

Use the separate Chromium **Passkeys & Security Keys** window for passkeys. The old in-window QR had no working phone connection. On an older build choose **Use Chromium dialog…** and scan the fresh code. Use **Ctrl+K** and type `>Check phone passkeys` to check the Bluetooth service, adapters and power state. A pending request can show guidance after 12 seconds. The new flow passed launch, cancellation, retry and broker suspension checks. Physical completion on a phone and hardware key remains open.

The stock helper rejects H.264 and AAC, including fragmented MP4 through Media Source Extensions. VP9, Opus and AV1 controls play. On an ARM64 MacBook Pro, three [public X videos](media-playback-plan.md#using-the-optional-media-engine) returned media error 4 and zero decoded frames in v0.3.0. All three played with the optional engine in v0.4.1. In v0.4.2 with [Magnetite 160.1.0-3](https://github.com/magnetite-browser/magnetite-cef/releases/tag/160.1.0-3) and Chromium 160.0.8195.80, all three started and resumed after switching tabs in isolated Wayland profiles. Signed-in feeds and protected streams remain unverified.

On Arch, use `OMASIUM_MEDIA_ENGINE=magnetite makepkg -si` with the verified v0.5.3 recipe. This third-party engine runs all tabs and can migrate profile data. Back up your closed profile before switching. See the [installation and rollback instructions](media-playback-plan.md#using-the-optional-media-engine). The optional build must pass `scripts/compat-probe media-playback --helper /path/to/omasium-cef --require-avc` or the equivalent strict playback check. A stock build is expected to fail that check.

**Ctrl+Shift+D** opens Page details with playback diagnostics and an explicit **Open in Chrome** or other installed browser option. Only the page address is handed over. The other browser uses its own sign-in. Private and internal pages have no handoff.

### Hands-on checks still needed

1. On the MBP and iPhone, enable Bluetooth, keep both devices online and nearby, and use a site with an existing iPhone passkey. Choose another device in Chromium’s native dialog. Scan its fresh QR code and approve on the phone. Confirm that the site shows a signed-in session and the dialog closes. If the phone remains on “Connecting”, cancel, run `>Check phone passkeys` and retry with a new code. Share only the step that stalled and the Bluetooth status. Keep QR codes and account details private.
2. In your own signed-in X feed, play two clips with sound, enter and exit fullscreen, switch tabs, then return and replay. Confirm audible output, picture and progress. The automated test covered three public posts, and a separate local clip passed decoded AAC, fullscreen and picture-in-picture checks.

## Recover windows

With Omasium closed, use the launcher's **Recover Windows** action or run `omasium --recovery`. Select **Last session** or **Previous checkpoint**, then click the windows to keep. Keys 1–9 toggle the corresponding rows. Enter restores your selection and Esc cancels. Selecting only a subset of the latest session saves the full set in the previous checkpoint. A normal restart still restores automatically when enabled.

**Open Safe Mode** or `omasium --safe-mode` starts with a temporary home, default settings, software page rendering, no extensions and no broker. It leaves the normal session untouched. Close it and open the ordinary browser to return.

With Omasium closed, use `omasium --list-recovery` to see the previous checkpoint's window IDs and tab, workspace and pin counts. Listing uses a read-only database connection and leaves URLs and titles out of the result. If no checkpoint exists, the command exits with an explanation.

- `omasium --recover-session` replaces the current session with all windows in that checkpoint.
- `omasium --recover-session=ID1,ID2` restores only the listed windows and their workspaces. Use IDs from the same recovery listing. Unknown or repeated IDs cancel recovery. The complete checkpoint remains available until the next ordinary session rotates it.
- `omasium --fresh-session --software` starts with a fresh tab, retaining profiles, workspaces and pins. The previous windows can be recovered with the commands above. Disabling tab restore in the configuration skips automatic reopening and retains a checkpoint after an interruption.

## Other workflows

- **Ctrl+Alt+P** floats the playing video with controls. **Ctrl+O** returns to the original page layout. The browser uses the largest visible, eligible playing video in the top-level document. It preserves the player and falls back to floating the entire tab when the player is unavailable or opts out.
- Import a selected Netscape HTML export, Chromium-family `Bookmarks` file or Firefox `places.sqlite` from Start. Review the counts and destination before merging. Undo the latest import in the same window and profile. A later edit to an affected bookmark cancels the entire undo.
- Use `omasium-ctl desktop status`, `set-default` and `restore-default` for HTTP(S) handling. Run `omasium --app=https://example.org/ --profile=Main` for a profile-bound window. `omasium-ctl desktop install-app example Example https://example.org/ --profile Main` adds a per-user entry and `omasium-ctl desktop remove-app example` removes it.
- Start with `OMASIUM_LAUNCHER=1` for opt-in `omasium-ctl desktop tabs` and `omasium-ctl desktop focus WINDOW TAB`. Use `omasium-ctl desktop pick` to search these tabs with `omarchy-menu-select`. The client queries the live application without maintaining a disk index. Picking a tab in an inactive workspace switches to that workspace. Owner `tab.list` includes the `workspace_id` and `workspace_active` fields. Activate an inactive tab before sending input.
- **Ctrl+L** accepts configured searches and `!gh`, `!mdn` and `!arch`. **Ctrl+Alt+D** saves to the Reading List. **Ctrl+Shift+D** opens Page details. Review the exact origin and profile before clearing visits or saved permissions. Clearing either leaves cookies and site storage intact.
- Use **Inspect to Agent** in the context menu or DevTools. The preview includes visible element geometry and selected styles. Copy it or insert it in the already running Agent tab. The browser checks the document and summary again before delivery and never presses Enter for you.
- Add an exact origin to `$XDG_CONFIG_HOME/omasium/styles.json`, for example `{"https://example.org":"p { line-height: 1.6 }"}`. Reload configuration to apply it. Remove the entry and reload to undo. Rules are local and shared across ordinary profiles. Private pages are excluded.

## Remaining work by roadmap item

The middle column describes current behavior and test coverage. Each right-hand entry remains part of the corresponding acceptance criteria.

| Item | v0.5.3 | Still open |
| --- | --- | --- |
| R1 | CEF test constructors repaired. CI compiles, lints and exercises CEF and live scenarios on both architectures. | Exercise recovery from hardware device loss. Apple M1 Pro GPU frame delivery passed at 100%, 150% and 200% in private Sway. |
| R2 | Wayland keyboard initialization handles late maps. Local startup passed 50 cycles with a persistent keyboard and 50 without. Accessible browser chrome stays mounted. AT-SPI checks cover focus and recovery. | Orca walkthrough and physical compositor and GPU recovery. |
| R3 | One application session registry checkpoints all ordinary windows in a SQLite transaction. Four tabs in two windows retained IDs and order after forced termination. | Shared workspace changes across independently held window models, monitor placement and the full split and restore matrix. |
| R4 | Background snapshots, writer lock, retry, clean-exit marker, transactional recovery checkpoint rotation, graphical and CLI selection, safe mode and reversible fresh start. | Full disk and power-loss tests. |
| R5 | Lua shortcuts, unbinds, site passthrough and supported user commands use the live dispatchers. Corrected shortcut conflicts. | Complete action parity, generated labels and conflict checks for every binding. |
| R6 | History retention and Save As are connected. CEF tests cover acceptance, cancellation and stale responses. | Desktop portal walkthrough, retention preview and complete settings audit. |
| R7 | Window and tab targeting, move results and stale IDs use the live registry. CLI and MCP share approval checks and exercise detach, guarded reattachment, split changes, reordering and moves without reloading the document. Snapshots have scoped pagination, stable references and explicit stale element errors. | Additional cross-workspace and multi-monitor coverage. |
| M1 | Twelve deterministic cases with byte ranges, pause, seek, replay, decoding, MSE and malformed data checks. Stripped builds record results. | Extend regression coverage to adaptive streams and prolonged playback. |
| M2 | Media failure categories, codec support and user-initiated page handoff. Compared public X posts on the same machine with both engines. The [live test](media-playback-plan.md#repeating-the-playback-checks) checks playback across tab switches. | Trace selected tracks and check network and Shield behavior in signed-in feeds. |
| M3 | Pinned opt-in runtime, isolated staging, provenance check, resource checksums and a strict media gate. | Distribution review for including a codec-enabled runtime in standard downloads. |
| M4 | Native playback on three public X posts. H.264/AAC tests include seeking, decoded audio samples, fullscreen, picture-in-picture and [30 minutes of playback](media-playback-plan.md#arm64-sustained-playback-on-20-december-2026) with 60 tab or window changes. | Signed-in feeds, speaker routing and power use on physical hardware. |
| D1 | Start page, selected bookmark sources, preview, atomic merge and conflict-aware undo. Reversible desktop commands. | Real portal and desktop routing, large-import progress and optional history migration. |
| D2 | Site visits, permissions, cookies, persistent storage and Cache Storage with profile and document checks. | Time ranges, active capture controls and global clearing. |
| D3 | Shared device writer, atomic bookmark and Reading List change tracking, incoming SQLite and search index rollback, two-device restart and retry tests. | Workspace and pin mutation journaling, complete live convergence, Markdown note conflicts and folder watcher. |
| D4 | Peek and floating-tab promotion preserve the live view. Tests cover drag between windows, undo, stable IDs and multiple saved split pairs. | More layouts, pin moves and multi-monitor coverage. |
| D5 | A playing VP9 or H.264 video fills the floating window with native controls. The same player keeps advancing both ways and restores its size and controls. | Cross-origin players, complex sites, audio continuity, camera, microphone, conferencing and screen-share qualification. |
| D6 | Bounded navigation and download event streams with cancellation, stale document handling and explicit unsupported errors. | Remaining event categories, supported request routing and developer-tool coverage. |
| D7 | URL and configurable search resolution, bangs and profile-filtered local recall. | Engine preview, full ranking and keyboard behavior matrix. |
| D8 | Extracted session, dispatch, access, import, style and inspection modules. Isolated live tests use disposable profiles. | Multi-day use, performance budgets and hardware benchmarks. |
| E1 | Profile-bound app windows, single-instance activation, return to browser and user desktop entries. | Full popup, permission and external-link matrix on installed systems. |
| E2 | Configured workspace mappings and initial pin templates survive reload. | Project picker, preview, undo, moved repositories and real desktop mapping tests. |
| E3 | Owner-only inspection preview and guarded clipboard or Agent insertion. Real context menu copy excludes form values. | End-to-end Agent terminal delivery and additional sanitized console summaries. |
| E4 | Owner viewport, element and bounded page PNG captures. Live tests verify three files and refusal to overwrite. | Very tall page tiling, fractional reference pixels, attachment UI and clipboard export. |
| E5 | Local origin-scoped styles, live reload, removal and restart checks. | Visual editor, selector highlighting, reversible preview and global toggle. |
| E6 | Profile-filtered recall includes indexed visits, articles and owner note bodies. | Rebuild, incremental maintenance, filters and ranking tests. |
| E7 | Opt-in on-demand listing and stable tab activation through the Omarchy menu. A disposable menu test covers inactive workspaces, duplicate titles and stale selections. | Live desktop menu walkthrough and screen-lock behavior. |
| P1 | The [v0.4.3 release workflow](https://github.com/bowerbird-si/omasium/actions/runs/50889267408) verified both architectures, native package contents, helpers and upgrades. The v0.4.2 ARM64 packages passed the [container tests](#repeating-a-native-package-upgrade) on Debian 13, Ubuntu 24.04 and 26.04, and Fedora 44. | Native package transactions on x86-64, portal downloads and real desktop integration on each distribution. |
| P2 | The ARM64 Arch media package retained a tab and bookmark through a v0.4.2 to v0.4.3 upgrade and restart. Restoring the profile preserved the saved data and created an undo backup. The portable installer retained the selected engine. | Verify downstream package transactions. The v0.4.3 workflow skipped the AUR update step. |
| P3 | Verified both architecture manifests and both archive formats. Updated Nix hashes from the published archives. For v0.4.2, evaluated both platforms and built the ARM64 package. | x86-64 Nix build, full NixOS desktop, downstream publication, channel expansion and release documentation automation. |
| P4 | Updated passkey and workflow guidance, desktop metadata, icon and demo validation. | Record and review new demos, update screenshots and complete the release support matrix. |

## Package and upgrade checks

### v0.5.3

The optional media engine now uses Magnetite 160.1.0-11 with Chromium 160.0.8195.91. Stock CEF stays at 158.0.7.

### v0.5.2

The optional media engine now uses Magnetite 160.1.0-9 with Chromium 160.0.8195.86. Stock CEF stays at 158.0.7.

### v0.5.1

Added background agent tab control without stealing focus or warping the OS cursor on Hyprland, hidden-space click fallback, iframe/OOPIF automation, tab-rail agent indicators, HTML5 KVM keyboard scancode fixes, 24-hour persistent agent session approvals, and a separate explicit **"Organize tabs and folders"** grant for external CLI/MCP clients (`organization.snapshot`, `folder.*`, `tab.move`, `tab.reorder`, `organization.apply` with `--dry-run`, and own-batch-only `organization.undo`), alongside `adblock` 0.14.0 and `accesskit` 0.25.2 updates. Verified locally and across both x86_64 and aarch64 GitHub Actions CI, including headless Sway `live-smoke --organize`, `--approval`, `--automation`, `--moves`, `--popup`, `--passkey`, and Magnetite H.264/AAC packaging on ARM64.

### v0.5.0

The window and controls moved from GPUI to [Rune](rune.md#what-was-checked). CI runs every test and live suite on both architectures without a GPU. GPU suites and an update in place from v0.4.3 passed on an ARM64 laptop before the last two rounds of fixes. Dragging tabs was checked on Sway, not on Hyprland. Intel, AMD and NVIDIA GPUs are untested.

### v0.4.4

Multi-plane (`1..=4`) DMA-BUF import, explicit `VK_QUEUE_FAMILY_FOREIGN_EXT`/`EXTERNAL` barriers, `sync_file` acquire fences, zero-link `dlopen("libvulkan.so.1")` GPU backend probing, the full 2D VT100/xterm/DEC/Kitty Agent terminal emulator, owner-only `shell.ui_tree` + `--dump-chrome-tree` headless Chrome inspection, background-tab link opening, and VRT NWS live theming were verified locally across the full workspace, CEF builds, CLI/MCP contract suites, and private Wayland sessions before release.

### v0.4.3

The [release workflow](https://github.com/bowerbird-si/omasium/actions/runs/50889267408) built both Linux architectures and tested upgrades from v0.4.2. The [CI suite](https://github.com/bowerbird-si/omasium/actions/runs/50889199325) and [security checks](https://github.com/bowerbird-si/omasium/actions/runs/50889200344) passed. The published checksums matched, the Arch recipe reproduced from source and the attestations for the checksum list, recipe and ARM64 archive identified commit `56171b1`.

The popup test exercises an embedded button, account selection by form submission, an HTTP redirect, a message back to the original frame and automatic close. It failed on v0.4.2. On v0.4.3 it passed with both engines. The live Claude test stopped at Google's sign-in screen before any credentials were entered.

### v0.4.2

The [release](https://github.com/bowerbird-si/omasium/releases/tag/v0.4.2) contains 14 assets. The checksums matched, and GitHub attestations for the checksum list, Arch recipe and ARM64 archive identified commit `d29ab24`. The Arch recipe reproduced byte for byte from source. Both standard archives use CEF 158. The [CI suite](https://github.com/bowerbird-si/omasium/actions/runs/50870131677) and [security workflow](https://github.com/bowerbird-si/omasium/actions/runs/50870131547) passed for that commit.

On ARM64, disposable Arch, Debian, Ubuntu and Fedora installations upgraded from v0.4.1. The Nix flake evaluated for both architectures. Its ARM64 package built and passed startup and upgrade tests in a container. The upgrade tests retained the tab and bookmark, checked database integrity, restored the pre-upgrade backup and verified that an undo backup was available.

The installed Arch media build restored a tab icon offline, cleared each category of site data separately, moved a tab between windows, undid the move and restored two splits. The recovery picker and Safe Mode also passed in a separate Sway session. All three public X videos played and resumed after switching tabs. Native passkey prompts opened for sign-in and registration, and cancellation and retry worked without a phone or account.

### v0.4.1

On 21 December 2026, the [published release](https://github.com/bowerbird-si/omasium/releases/tag/v0.4.1) had 14 assets. The checksums matched, the Arch recipe reproduced from source, and the signed checksum list, recipe and native ARM64 archive matched commit `46fc751`. The Linux archives for both architectures used stock CEF 158. The separate ARM64 media build passed the twelve playback cases with CEF 160.1.0, including native H.264 and AAC.

The installed ARM64 media build played all three public X clips before and after a tab switch. Native passkey prompts opened for both sign-in and registration. The test canceled each prompt and verified that the broker resumed. No phone or account participated in the test. The [CI suite](https://github.com/bowerbird-si/omasium/actions/runs/50836615691) and [security workflow](https://github.com/bowerbird-si/omasium/actions/runs/50836615710) passed for the release commit.

The ARM64 Nix package built from the new archive and launched in private Sway with and without a persistent keyboard. The in-place test retained a tab and bookmark from v0.4.0, passed SQLite integrity checks and reopened twice. This used Nix inside a container. A full NixOS desktop remains untested.

### Package requirements

Ubuntu can restrict unprivileged user namespaces. The Debian package supplies an [AppArmor profile](../packaging/ubuntu/omasium-cef) that permits the installed Chromium helper to create its sandbox, following the [Ubuntu application profile guidance](https://documentation.ubuntu.com/release-notes/24.04/#unprivileged-user-namespace-restrictions). On a system with this restriction use the installed package. The profile only matches `/usr/lib/omasium/omasium-cef`. Portable archives at other paths may fail to start there.

The v0.4.3 release builds test startup and migration from v0.4.2 with disposable data. An earlier ARM64 migration from stock v0.3.0 to the optional v0.4.1 media build preserved the bookmark and tab through a second launch. Run `scripts/upgrade-smoke --old /path/to/old/bin/omasium --new /path/to/new/bin/omasium` to verify a saved bookmark, restored tab, SQLite integrity and a second restart. Each browser needs its own matching helper and runtime.

The RPM requires `atk` and `at-spi2-atk` for Chromium on Fedora. Release builds run `scripts/test-linux-packages VERSION ARCH DIST` to compare the native payloads, desktop integration and engine against the tested portable archive. Local execution needs libarchive’s `bsdtar` and the RPM CLI to check RPM metadata.

### Repeating a native package upgrade

Run these checks in the source checkout as a regular user with rootless Podman and its init helper. Supply verified releases for the native CPU. The script starts a disposable container, installs the older package and performs a package-manager upgrade. It runs the Chromium check before bringing in the compositor so that extra desktop packages cannot hide missing browser dependencies. A separate Sway session tests startup with and without a keyboard, migrates a saved tab and bookmark between the installed binaries, checks a second restart and removes the package. The container has no access to the host browser or desktop.

```sh
arch=$(uname -m)
old="omasium-0.5.2-linux-$arch"
new="omasium-0.5.3-linux-$arch"
scripts/test-native-upgrade debian "$old.deb" "$new.deb"
scripts/test-native-upgrade ubuntu "$old.deb" "$new.deb"
scripts/test-native-upgrade ubuntu-26.04 "$old.deb" "$new.deb"
scripts/test-native-upgrade fedora "$old.rpm" "$new.rpm"
```

The x86-64 v0.3.0 browser requires glibc 2.43. It cannot serve as the old executable on Debian 13 or Ubuntu 24.04. Use v0.4.0 or newer as the source release there. Both architectures of v0.4.0 and v0.4.1 were built on Ubuntu 24.04. The [glibc check](../scripts/check-glibc) rejects binaries and libraries requiring a version above 2.39. The optional media engine is verified separately.

## Local verification

Run the following on a configured Linux build machine. Live cases start a disposable compositor. They do not need an existing browser or signed-in account.

```sh
cargo test --locked --workspace
cargo test --locked --workspace --features cef
cargo clippy --locked --workspace --all-targets --features cef -- -D warnings
cargo build --locked --features cef -p omasium -p omasium-cli -p omasium-mcp --bins
scripts/live-smoke
scripts/startup-smoke
scripts/presentation-smoke
scripts/live-smoke --recovery
scripts/reliability-smoke
scripts/live-smoke --moves
scripts/live-smoke --popup
scripts/live-smoke --passkey
scripts/live-smoke --approval
scripts/live-smoke --automation
scripts/live-smoke --inspect
scripts/input-smoke
scripts/a11y-smoke
scripts/test-desktop
scripts/test-install-user
scripts/test-arch-release.sh
scripts/compat-probe media-playback
```

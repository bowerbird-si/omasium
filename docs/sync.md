# Omasium Multi-Device Sync Architecture

16 December 2026 · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Feature tree](features.md) · [Reader & Reading List](reader.md) · [Memory architecture](memory.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Decisions](decisions.md)

**Goal.** Let Omarchy users keep bookmarks, pins, workspaces, Reading List Markdown files, and open-tab awareness in sync across laptops, desktops, and devboxes (`mbp`, `rz`, `pi`) without forcing a cloud account — supporting **Manual / Folder / Git**, **Tailscale Direct P2P (+ headless relay)**, and an optional **Bowerbird Account (zero-knowledge E2EE)** over a single local-first sync engine.

**Default.** `sync.mode = "off"`. Omasium makes zero network sync connections and asks for no account on first launch.

---

## 1. One sync engine, three pluggable transports

Rather than building three separate sync implementations, `omasium-sync` separates **the conflict-free local data model** from **how encrypted change logs and blobs move between devices**:

```text
omasium-store (SQLite: ULIDs + HLC timestamps + tombstones) + Reading List (.md + assets)
                                      │
                        ┌─────────────▼─────────────┐
                        │   omasium-sync (Rust)     │
                        │  • Per-device op-logs     │
                        │  • Content-addressed blobs│
                        │  • Client-side E2EE       │
                        └─────────────┬─────────────┘
          ┌───────────────────────────┼───────────────────────────┐
          ▼                           ▼                           ▼
   1. Manual / Folder          2. Tailscale Direct         3. Bowerbird Account
   • Syncthing / Git           • tailscaled LocalAPI       • Zero-knowledge E2EE
   • Nextcloud / rsync         • Paired Ed25519 + Noise    • Passkey / OAuth login
   • Encrypted bundle          • Optional headless relay   • Self-hostable relay
     export / import             on Pi or devbox             (sync.bowerbird.si)
```

| Mode | Setup friction | Always-on / offline | External server | Best for |
| --- | --- | --- | --- | --- |
| **1. Manual / Folder / Git** | Zero accounts; point at any synced folder or export/import encrypted bundles | Eventual (syncs whenever Syncthing/Git/rsync runs) | None | Privacy purists, dotfiles-in-Git users, BYO sync |
| **2. Tailscale Direct (P2P)** | Zero accounts; auto-discovers tailnet peers, one-time device pair check | Direct when both awake; **always-on async** when paired with a headless `omasium sync relay` on a Pi or devbox | None (tailnet only) | Omarchy multi-device users running Tailscale |
| **3. Bowerbird Account (E2EE)** | One Bowerbird login + recovery key / QR transfer from an existing device | Always-on relay across any network (including future mobile companions) | Bowerbird E2EE relay (or self-hosted) | Users without Tailscale and instant setup on a fresh Omarchy box |

---

## 2. What syncs — and the sign-in boundary

Browser data divides into three distinct trust tiers. Syncing everything blindly creates both security holes and broken web sessions.

### Tier A · Synced state (opt-in by category)

| Category | Default when sync is on | Sync semantics |
| --- | --- | --- |
| **Bookmarks & Pins** | On | Syncs saved bookmarks, pin titles, pin home URLs, current URLs, and workspace assignment. |
| **Reading List** | On | Syncs plain-text `.md` files ([reader.md](reader.md)), tags, `unread` / `reading` / `archived` status, scroll progress, and optionally cached offline assets (`assets/<slug>/`). |
| **Workspaces & Profile definitions** | On | Syncs workspace names, pins, project labels, and profile definitions (`Main`, `Studio`, etc.). **Hyprland display/slot mappings remain device-local** because monitor layouts differ between machines. |
| **Open tabs** | `device_list` | Each device publishes a lightweight snapshot of its open ordinary tabs. Omasium **never overwrites another machine’s open window layout**; instead, `Ctrl+K` and Workspaces list **“Open on mbp” / “Open on rz”** and offer **Send tab** or **Pull workspace**. |
| **Extensions & non-secret preferences** | On | Syncs installed extension IDs (e.g. uBlock Origin Lite, Bitwarden/1Password) and non-secret browser settings so a fresh Omarchy install reaches parity quickly. |
| **History** | Off *(opt-in per profile)* | Cleaned URLs, titles, timestamps, and scope only. Never includes form values, private visits, loans, or agent sessions. |

### Tier B · Active site sign-ins and cookies

Re-authenticating across devboxes is real friction, so Omasium addresses it directly without enabling continuous live cookie mirroring:

- **Why Omasium does not continuously sync live cookies:**
  1. **Blast radius:** Active session cookies bypass passwords, 2FA, and passkeys. Continuously replicating them turns a sync store into a live master key for every signed-in account.
  2. **Refresh-token & DBSC breakage:** Modern identity providers rotate refresh tokens and bind sessions to device keys (Device Bound Session Credentials). Mirroring one live cookie jar across two simultaneously active machines routinely invalidates both sessions.
  3. **OS keyring & SQLite lock contention:** Chromium encrypts cookies with the host OS keyring and holds active database locks while running.
- **How Omasium removes sign-in friction safely:**
  1. **First-class passkeys and password managers:** Verified in Phase 3 ([implementation.md](implementation.md#phase-3-compatibility-decisions)) and paired with extension-list sync so Bitwarden, 1Password, hardware security keys, and phone QR sign-in work immediately on a new device.
  2. **Explicit one-time Profile Bootstrap (`omasium profile transfer`):** When setting up a new personal devbox over paired Tailscale or a local encrypted channel, the owner can intentionally trigger a **one-time, user-confirmed profile transfer** (`omasium profile transfer Main --to rz`). It exports a clean snapshot when the source profile is quiescent, transfers it end-to-end encrypted, warns clearly about DBSC/rotating-token sites that may still ask to re-verify, and never runs continuously in the background.
  3. **Clean-URL Send tab:** Sending a tab to another device transfers only the URL and optional workspace target — never cookies or form drafts.

### Tier C · Strictly device-local (never synced)

- Private windows and ephemeral browsing sessions
- External CLI agent sessions, isolated workers, active grants, loans, and private 2FA hand-offs ([plan.md](plan.md#default-contract-for-external-agents))
- Hyprland monitor-to-slot mappings (configure per-host branches in `config.lua` instead)
- Chromium HTTP caches, GPU shader caches, compiled V8 bytecode, and raw live `Cookies`/`LocalStorage`
- User `~/.config/omasium/config.lua` by default (so Omasium never fights Git/chezmoi/stow dotfiles; optional explicit sync can be opted into separately)

---

## 3. Sync-ready data model (Phase 4 foundation)

Sync does not need to delay Phases 2–5, **provided Phase 4’s SQLite schema (`omasium-store`) is sync-ready from day one.** Retrofitting sync onto integer auto-increment keys and hard `DELETE`s is expensive; designing for it upfront costs almost nothing:

1. **Stable ULID primary keys:** Every syncable entity (bookmark, pin, workspace, profile definition, reading-list item, history visit) gets a globally unique ULID at creation time — never a local auto-increment integer.
2. **Hybrid Logical Clock (HLC) timestamps:** Every mutable record/field stores `(wall_ms, counter, device_id)` so edits compare deterministically even with modest clock skew across offline machines.
3. **Soft-delete tombstones:** Deleting a bookmark, pin, or reading-list item writes a `deleted_at_hlc` tombstone instead of an immediate hard delete, ensuring deletions propagate cleanly before periodic tombstone compaction (e.g. after 90 days or once all paired peers acknowledge the cursor).
4. **Per-device append-only op-logs (`ops/<device-id>.jsonl`):** Each device appends only to **its own** log file. Because no two devices ever write the same op-log file, folder sync (Syncthing, Git, Nextcloud) produces **zero file-level merge conflicts**.
5. **Deterministic merge rules:**
   - **Bookmarks, pins, workspaces, profiles, reading-list status:** Per-field Last-Writer-Wins (LWW) by HLC, with fractional-index ordering keys for stable pin/bookmark order.
   - **Reading List `.md` files:** Content-addressed by `sha256`; offline edits to the same article body on two devices preserve a clearly named conflict copy rather than silently discarding notes.
   - **Open tabs:** Replaced atomically per `device_id` (`devices/<device-id>.json`), never merged into a single tab strip.

---

## 4. Transport specifications

### Mode 1 · Manual / Folder / Git (`sync.mode = "folder"`)

Writes deterministic, human-inspectable files into a user-chosen directory (e.g. `~/Sync/omasium` or a Git repository):

```text
~/Sync/omasium/
├── manifest.json                 # Schema version, known device IDs & compaction cursors
├── ops/
│   ├── dev_01jf8a_mbp.jsonl      # Append-only operations authored by mbp
│   └── dev_01jf8b_rz.jsonl       # Append-only operations authored by rz
├── devices/
│   ├── dev_01jf8a_mbp.json       # Latest open-tab snapshot for mbp
│   └── dev_01jf8b_rz.json        # Latest open-tab snapshot for rz
└── reading-list/                 # Optional direct mirror of plain-text .md + assets/
```

- Works out of the box with **Syncthing**, **Git**, **Nextcloud**, **Dropbox**, or `rsync`.
- For air-gapped or manual transfers without a folder watcher, `omasium sync export <path.omasium-sync>` and `omasium sync import <path.omasium-sync>` produce/consume single-file, optionally passphrase-encrypted delta bundles.

### Mode 2 · Tailscale Direct P2P + Headless Relay (`sync.mode = "tailscale"`)

Built specifically for Omarchy multi-device workflows with **zero accounts and zero cloud servers**:

- **Discovery:** Queries the local Tailscale daemon socket (`/var/run/tailscale/tailscaled.sock`, `LocalAPI`) to inspect tailnet membership and locate peers advertising the Omasium sync service.
- **Explicit pairing & end-to-end encryption:** Even on a shared family or team tailnet, Omasium **never auto-syncs with untrusted peers**. Pairing `mbp` ↔ `rz` exchanges **Ed25519 device identities** and verifies a **6-word Short Authentication String (SAS)** (`omasium sync pair rz`). All peer traffic runs over mutual-authenticated **Noise / TLS 1.3** inside the WireGuard tunnel.
- **Live interactions:** Sub-second delta sync, instant **“Open on rz”** tab lists in `Ctrl+K`, and one-chord **Send tab to `rz`**.
- **Headless relay mode (`omasium sync relay`):** Pure P2P breaks when a laptop sleeps before a desktop wakes. Omasium ships a tiny headless Rust daemon mode (`omasium sync relay`, ~10 MiB RSS, **zero GPUI or Chromium dependencies**) designed to run on an always-on Raspberry Pi (`pi`) or devbox (`rz`). Paired devices push encrypted op-log segments and blobs to the relay, giving Tailscale users **always-on asynchronous sync with zero third-party cloud**.

### Mode 3 · Bowerbird Account E2EE Cloud (`sync.mode = "bowerbird"`)

For users who do not run Tailscale, want effortless setup on a freshly installed Omarchy machine, or later connect a mobile companion:

- **Authentication:** Sign in once with a Bowerbird account (Passkey or OAuth device flow) to authenticate against `sync.bowerbird.si` — or any self-hosted server running the same open relay protocol via `sync.bowerbird.endpoint`.
- **Zero-knowledge client-side E2EE:**
  - Every sync vault uses a randomly generated 256-bit **Sync Master Key**, wrapped client-side with an Argon2id-derived key from the user’s **24-word recovery key / sync passphrase** (cached in the local OS keyring once unlocked, or transferred directly via QR / short pairing code from an already-paired device).
  - All op-log chunks, device snapshots, and Reading List `.md`/asset blobs are authenticated-encrypted (`XChaCha20-Poly1305`) **before leaving the device**.
  - The Bowerbird relay stores only opaque encrypted chunks, byte counts, and monotonic sequence cursors — it never sees URLs, page titles, workspaces, or Reading List contents.
- **Control & revocation:** Users can list paired devices, revoke a lost laptop (triggering key rotation for subsequent writes), export their entire vault to Folder/Manual mode at any time, or delete all remote ciphertext (`omasium sync wipe-remote`).

---

## 5. UX, CLI, actions and Lua configuration

### Quiet UI contract

- When `sync.mode = "off"`, **no sync UI, badge, or account prompt appears anywhere** in the window.
- When enabled:
  - `Ctrl+K` and the Workspaces switcher gain a quiet **Other devices** section (`mbp`, `rz`) showing open tabs and one-key **Open here** / **Pull workspace**.
  - The palette and right-hand Tab Details inspector offer **Send tab to `<device>`** and a compact status line (`Synced · Tailscale (rz, pi)` or `Synced · Bowerbird E2EE`).
  - Device pairing, profile bootstrap transfer, and remote wipe always require explicit human confirmation in browser-owned chrome.

### CLI & shared action catalog

All sync actions register once in `omasium-protocol` ([cli.md](cli.md)):

```sh
# Status & manual sync
omasium sync status --json
omasium sync now

# Folder / manual bundles
omasium sync export ~/backups/omasium-2026-12-16.enc --encrypt
omasium sync import ~/backups/omasium-2026-12-16.enc

# Tailscale P2P & headless relay (e.g. on pi or rz)
omasium sync peers
omasium sync pair rz
omasium sync unpair old-laptop
omasium sync relay --listen tailscale --store ~/.local/share/omasium-relay

# Cross-device tab actions & one-time devbox profile bootstrap
omasium sync tabs --device mbp --json
omasium sync send-tab t12 --to rz
omasium sync pull-workspace shell --from mbp
omasium profile transfer Main --to rz

# Bowerbird E2EE account
omasium sync login bowerbird
omasium sync wipe-remote
```

| Action ID | Permission class | Notes |
| --- | --- | --- |
| `sync.status` / `sync.now` | Owner UI / Owner CLI | Reports transport health, last cursor, pending op count, and paired peers. |
| `sync.pair` / `sync.unpair` | Owner human confirmation | Requires SAS confirmation for peer pairing; cannot be self-approved by external CLI clients. |
| `sync.send_tab` / `sync.pull_workspace` | Owner UI / Owner CLI | Sends clean URL(s) or pulls workspace tab list from another paired device. |
| `sync.export` / `sync.import` | Owner UI / Owner CLI | Writes/reads local sync bundles. |
| `profile.transfer` | Owner human confirmation | Explicit one-time encrypted profile bootstrap over paired Tailscale/local link. |

### Lua configuration (`~/.config/omasium/config.lua`)

```lua
local host = omasium.host -- e.g. "mbp" or "rz"

return {
  sync = {
    mode = "tailscale", -- "off" | "folder" | "tailscale" | "bowerbird"
    device_name = host,

    -- Mode 1: Manual / Syncthing / Git folder
    folder = {
      path = "~/Sync/omasium",
      encrypt = false, -- keep plain .md / .jsonl for Syncthing or Git
    },

    -- Mode 2: Tailscale direct + optional always-on relay peer
    tailscale = {
      relay_peer = "pi", -- optional headless `omasium sync relay` node
    },

    -- Mode 3: Bowerbird zero-knowledge E2EE relay (or self-hosted)
    bowerbird = {
      endpoint = "https://sync.bowerbird.si",
    },

    include = {
      bookmarks = true,
      pins = true,
      reading_list = true,
      reading_list_assets = "local", -- "local" | "none"
      workspaces = true,
      open_tabs = "device_list",     -- "off" | "device_list"
      extensions = true,
      history = false,               -- opt-in per profile
    },
  },

  -- Hyprland mappings stay device-local using host checks
  workspaces = {
    {
      name = "shell",
      project = { repo = "~/Projects/shell" },
      desktop = host == "mbp"
        and { display = "laptop", slot = 2 }
        or  { display = "DP-1", slot = 2 },
    },
  },
}
```

---

## 6. Verification gates and phased rollout

### Headless sync test suite (`omasium-sync`)

Runs in `cargo test --locked --workspace` with simulated clocks, mock transports, and zero GPUI/CEF dependencies:

- **Convergence & offline partitions:** Two and three simulated devices edit bookmarks, pin home URLs, workspace assignments, and Reading List status concurrently while disconnected, then reconnect and converge identically regardless of delivery order.
- **Tombstone propagation:** Deleting a bookmark or forgetting a history entry on device A removes it on device B after reconnect and does not resurrect from stale snapshots.
- **Zero-conflict folder sync:** Concurrent writes from two devices into a shared directory touch disjoint `ops/<device-id>.jsonl` files and merge cleanly with zero file overwrite loss.
- **Crypto & trust boundaries:** Tampered AEAD ciphertext, wrong vault key, and unpaired Tailscale peers are rejected. Private tabs, active CLI grants, loans, and 2FA hand-offs never enter the op-log.

### Roadmap placement

| Phase | Sync deliverable |
| --- | --- |
| **Phase 4 · Browser state & actions** | Build `omasium-store` SQLite schema with **ULID primary keys, HLC timestamps, and soft-delete tombstones** from day one so sync requires zero schema rewrite later. |
| **Phase 8 · History & daily use** | Ship **Mode 1 (Manual / Folder / Git)** in `omasium-sync` — bookmarks, pins, workspaces, Reading List `.md` + assets, and `omasium sync export/import`. |
| **Phase 10–12 · Multi-device & release** | Ship **Mode 2 (Tailscale Direct P2P + headless `omasium sync relay`)**, live **Other devices** tab list, **Send tab**, and one-time **`omasium profile transfer`**. |
| **Phase 12–13 · Bowerbird relay** | Ship **Mode 3 (Bowerbird Account zero-knowledge E2EE relay)** + self-hostable relay binary after independent crypto/protocol review. |

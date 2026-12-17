# Omasium Extensions, Password Managers, Autofill & Linux Passkeys

17 December 2026 · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Decisions](decisions.md) · [Native Rust Shield](shield.md) · [Right panel](right-panel.md) · [Memory architecture](memory.md) · [Sync](sync.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Open design backlog](open-questions.md)

**Goal.** Give Omasium rock-solid password-manager autofill, essential MV3 extensions, and first-class Linux passkeys (extension, hardware FIDO2, and phone hybrid QR) inside windowless CEF without turning the 30 px top bar into icon clutter, without building a proprietary password vault, and without ever leaking credentials to external agents.

---

## 1. CEF 158+ Chrome-Runtime / Alloy-OSR reality & two-tier strategy

Omasium pins CEF 158 (Chrome runtime bootstrap globally, Alloy style for GPUI off-screen rendering). Upstream CEF behavior (`CEF #3859`, `#3681`, `#3505`, `#3886`, `#4407`) separates what Chromium's engine executes from what Chrome's C++ Views toolbar draws:

| Capability in Alloy OSR (with Chrome runtime) | Engine status | Omasium ownership |
| --- | --- | --- |
| MV3 service workers, content scripts (incl. `"world": "MAIN"`), `chrome.storage`, `declarativeNetRequest` | Works in Chromium engine | Managed per human profile by `omasium-cef` |
| Native Messaging (`chrome.runtime.connectNative`) | Works via standard Linux host JSON manifests | Resolved from Omasium + opt-in Chromium dirs |
| Chrome Views toolbar, `chrome://extensions`, Web Store 1-click install, native `chrome.action` popup bubbles | **Absent** in Alloy OSR | Replaced by Omasium's lean GPUI Extension Host |
| Chrome-style WebAuthn modal (`AuthenticatorRequestDialogView`) | Clipped or unavailable inside Alloy OSR (`CEF #3886`) | Routed to transient Chrome-style Wayland popup (or native Rust CTAP2 GPUI sheet) |

Because ad/tracker blocking is already handled natively in Rust ([shield.md](shield.md)) rather than through an extension, Omasium's extension surface only needs to be rock-solid for essential user workflows (password managers, DevTools extensions, niche MV3 utilities). Omasium pairs two complementary tiers:

1. **Tier 1 · Lean GPUI Extension Host (Primary):** Native CRX unpack/update lifecycle, GPUI-anchored OSR action popovers, and zero-friction Linux `NativeMessagingHosts` so **1Password**, **Bitwarden**, **Proton Pass**, and **KeePassXC-Browser** work cleanly.
2. **Tier 2 · Optional Native Vault Bridge (`omasium-vault`):** Zero built-in password storage; a pluggable local CLI/socket bridge (`1password-cli (op)`, `rbw`/Bitwarden, `keepassxc`, `pass`/`gopass`) behind a trusted GPUI autofill picker. Saves 40–80 MiB RAM per profile for terminal-first users and provides an immediate fallback if Phase 3 uncovers any vendor-specific Alloy quirk.

---

## 2. Lean GPUI Extension Host & Linux Native Messaging

### 2.1 Profile-scoped lifecycle (no `chrome://extensions` dependency)
- **Install & unpack:** `omasium ext install <id-or-crx>` (or drag/paste in `Archive → Extensions`) downloads or reads a CRX3 package, strips the CRX3 header into a verified ZIP, and unpacks it to:
  `~/.local/share/omasium/profiles/<profile>/extensions/<extension-id>/<version>/`
- **Updates:** Background ETag/XML checks against the standard Chrome Web Store update endpoint (`clients2.google.com/service/update2/crx`, zero cookies, zero user tracking) stage new versions cleanly and activate on reload/restart.
- **Management:** Installed extensions, versions, host permissions, and per-profile enable/disable switches live in **`Archive → Extensions`** (inside `Ctrl+H`) and `omasium ext` — never relying on Chrome's missing internal pages.
- **No blanket Chrome Web Store claim:** Omasium publishes an explicit compatibility matrix from Phase 3 onward instead of promising arbitrary Chrome Views-only extensions.

### 2.2 GPUI-anchored extension popovers (`action.default_popup`)
Alloy OSR cannot render Chrome's Views bubble, so Omasium renders real extension popups directly through its own Phase 2.5 zero-copy overlay compositor:

1. Clicking a pinned top-bar extension icon (or invoking it from `About`, `Ctrl+K`, or a bound shortcut) spawns a secondary off-screen `CefBrowser` inside the **exact same `CefRequestContext`** as the active tab, navigated to `chrome-extension://<id>/<action.default_popup>`.
2. `omasium-cef` delivers the popup's DMA-BUF / owned surface to GPUI, which frames it inside an Omarchy-themed anchored popover directly below the 30 px top bar (clamped to the window bounds, full keyboard focus & IME support, auto-sized to the popup's intrinsic `min/max` dimensions).
3. Extensions that react programmatically via `chrome.action.onClicked` or `chrome.windows.create({ type: "popup" })` (for example 1Password or Bitwarden unlock prompts) are intercepted in `CefLifeSpanHandler::OnBeforePopup` and routed cleanly into the same anchored GPUI popover rather than failing silently or spawning rogue frameless windows.
4. **Escape stack:** An open extension popover or GPUI Vault Picker sits at **slot #3** of the [Escape stack](right-panel.md#explicit-escape-stack-top-first) (same tier as `Ctrl+K` and workspace dropdown), closing cleanly on `Esc` or outside click without disturbing the page or docked Right Panel.

### 2.3 Linux Native Messaging & `omasium setup vault`
Native Arch/Omarchy packaging avoids Flatpak and Snap Unix-socket sandboxing that breaks desktop password-manager bridges on Linux.

- **Manifest search order:**
  1. `~/.config/omasium/NativeMessagingHosts/` (user-scoped Omasium manifests)
  2. `/etc/omasium/native-messaging-hosts/` (system package manifests)
  3. **Opt-in read-only fallback (`extensions.read_chromium_native_hosts = true` by default):** `~/.config/chromium/NativeMessagingHosts/` so **KeePassXC (`keepassxc-proxy`)** and **Bitwarden Desktop** pair out of the box without manual JSON duplication.
- **1Password desktop unlock (`/etc/1password/custom_allowed_browsers`):**
  1Password on Linux refuses browser connections unless the browser binary name is listed in `/etc/1password/custom_allowed_browsers` (owned by `root:root`, mode `0755`, containing `omasium` and `omasium-cef`).
  Running `omasium setup vault` inspects installed password managers (`1password`, `bitwarden`, `keepassxc`, `rbw`, `pass`/`gopass`), checks native-messaging manifest visibility, and prints or guides the exact one-time allowlist setup step (never silently invoking `sudo`).

---

## 3. Optional Native Vault Bridge (`omasium-vault`) — No Built-in Vault

Omasium **never** ships a built-in password database or proprietary master-password sync. Users who prefer a zero-extension setup — saving **40–80 MiB RAM** per profile while avoiding MV3 background workers — can enable the optional Rust `omasium-vault` bridge against their existing local manager:

| Backend (`vault.backend`) | Local integration | Notes |
| --- | --- | --- |
| `"1password"` | `op` CLI (paired with 1Password Desktop biometric/Polkit unlock) | Zero browser extension required; honors account vaults |
| `"bitwarden"` | `rbw` (unofficial Rust Bitwarden daemon) | Already unlocked in memory; sub-20 ms lookup, no Electron overhead |
| `"keepassxc"` | Local `keepassxc-proxy` socket / `keepassxc-cli` | Local `.kdbx` file; works offline on Omarchy & Asahi |
| `"pass"` / `"gopass"` | Standard Unix GPG/age password store | Ideal for keyboard-first Arch/Omarchy setups |
| `"off"` *(default)* | Disabled | Use Tier 1 password-manager extensions instead |

### Autofill UX & strict origin security
- **Explicit trigger:** Press **`Ctrl+Shift+\`** anywhere on a login form, or click a single subtle inline key chip that appears only when a real password (`type="password"`) or `autocomplete="username|current-password|one-time-code"` input has focus.
- **Trusted GPUI Vault Picker:** Drawn natively by GPUI outside the web viewport so the website cannot read, cover, or spoof credential choices. Shows the **verified committed origin**, active **profile** (`Main` / `Studio`), matching logins, and a live **TOTP** fill/copy action (auto-clears clipboard after `vault.clear_clipboard_secs = 30`).
- **Exact origin matching:** Queries strictly by committed **eTLD+1 / exact origin** from the trusted browser frame state — never trusting page-supplied strings and **never** silently autofilling into cross-origin `<iframe>`s or hidden fields (an explicit mismatch warning requires confirmation).
- **Trusted CEF input injection:** Fills username/password/OTP via CEF's trusted keyboard/input events into the focused element, never exposing plaintext secrets to `window` globals, console logs, or page scripts.

---

## 4. Three-path Linux passkeys & WebAuthn (Phase 3 gate)

Working Linux passkeys are a **hard daily-driver release gate** ([implementation.md](implementation.md#phase-3-compatibility-decisions)). Omasium supports all three real-world passkey paths with clean conflict handling and a strict security boundary:

### 4.1 Path 1 · Password-manager extension passkeys (1Password, Bitwarden, Proton Pass)
- Modern MV3 password managers register content scripts in **`"world": "MAIN"`** to intercept `navigator.credentials.create()` and `navigator.credentials.get()` directly in page JavaScript — requiring **no** Chrome C++ Views WebAuthn modal.
- **Dual-extension conflict detector:** Enabling two passkey-capable extensions simultaneously in the same profile causes Main World hook races that silently lock users out of passkey sign-in. Omasium detects >1 enabled passkey-capable extension per profile and surfaces a single clear warning in **`About`** and **`Archive → Extensions`** so the owner designates one active provider.

### 4.2 Path 2 · Native GPUI Passkey Modal (`omasium-webauthn` — Hybrid QR + USB FIDO2)
- **Primary architecture (100% integrated Omarchy-themed GPUI modal — never a separate Chromium window by default):**
  - CEF 158 does not expose Chromium's internal `AuthenticatorRequestDialogDelegate` publicly, so letting Chromium handle `navigator.credentials` spawns an unstyled, separate Chromium Views popup window (`"Passkeys & Security Keys"`).
  - Instead, `omasium-cef` intercepts `navigator.credentials.create({ publicKey })` and `navigator.credentials.get({ publicKey })` at document-start V8 context creation (immune to page CSP, with browser-process verification of `frame.url()`, `rpId` eTLD+1 suffix, and cross-origin `Permissions-Policy`) and delegates the ceremony to Omasium's pure-Rust **`crates/omasium-webauthn`** engine (`webauthn-authenticator-rs` CTAP2 USB `hidraw` + Hybrid/caBLE v2 Bluetooth + Noise WebSocket tunnel).
  - All user interaction renders inside a **trusted, Omarchy-themed GPUI Passkey Modal** anchored directly inside the active Omasium window (warm scrim, zero separate OS window):
    - Verified Relying Party (`rpId`), active profile, and `"Sign in with passkey"` / `"Create passkey"` header (`Esc` rejects cleanly with `NotAllowedError`).
    - **Phone / Tablet (Hybrid caBLE v2):** generates the real `FIDO:/...` pairing URI and renders a crisp, high-contrast **native GPUI vector QR code** with live stage feedback (`Scan with phone camera` → `Connecting over Bluetooth…` → `Confirm on phone`).
    - **USB / NFC Security Key (`hidraw` CTAP2):** runs concurrently, detecting insertion live (`Touch your security key`), rendering an Omarchy-themed masked **PIN input** with live retry count, and an **Account Chooser** for multi-account resident keys.
    - **Inline diagnostics:** if `/dev/hidraw*` udev rules or BlueZ (`bluetoothd`) are unavailable, surfaces a calm 1-line fix inline instead of hanging silently.
- **Explicit fallback escape hatch:** A subtle bottom link (*"Use Chromium dialog…"*) and *"Open in external browser"* remain available on explicit click for obscure WebAuthn extensions not yet handled natively — never popped up automatically as a separate Chromium window.

### 4.3 Path 3 · Hard security & authority boundaries
- **Owner-only & profile-bound:** Extensions, native messaging, `omasium-vault`, and WebAuthn/passkeys belong strictly to the active human profile (`Main` vs. `Studio` never share extension storage, vault queries, or resident credentials).
- **Private windows:** Extensions and `omasium-vault` autofill are **disabled by default** in Private windows. Individual password-manager extensions may be explicitly allowed in Private windows via `Archive → Extensions` or `config.lua` (`extensions.allow_in_private`), matching Chromium's opt-in model.
- **Zero agent access + automatic Private Step:**
  - External agent workers (`app-omasium-agents.slice`), the Right Panel's embedded `Agent` tab (`OMASIUM_SESSION_TOKEN`), `omasium run`, and the `organize` grant **never** load extensions, **never** query `omasium-vault`, and **never** invoke WebAuthn/passkey prompts.
  - Whenever a supervised tab focuses a password field, opens the GPUI Vault Picker, or triggers a WebAuthn ceremony, Omasium's Rust broker **automatically suspends external access into a Private Step** (halting CLI reads, captures, and input until the human finishes and explicitly decides whether to resume).

---

## 5. Minimal top-bar & `About`-tab UX (zero icon clutter)

Omasium preserves the spatial permanence and calm density of the [30 px top chrome bar](right-panel.md#1-spatial-permanence-unified-30-px-top-chrome-bar):

```text
Default (0 pinned extension icons — top bar completely untouched):
┌─────────────────────────────────────────────────────────────────────────┐
│ ◧  shell ▾    🔒 github.com/omarchy/shell/pull/482        ⌕         ◨• │
└─────────────────────────────────────────────────────────────────────────┘

Optional (user pinned 1 password manager, max 2 slots left of ◨•):
┌─────────────────────────────────────────────────────────────────────────┐
│ ◧  shell ▾    🔒 github.com/omarchy/shell/pull/482        ⌕   🔑    ◨• │
└─────────────────────────────────────────────────────────────────────────┘
```

- **0 default / max 2 user-pinned slots:** No Chrome "puzzle piece" button and no default extension strip. Users may pin at most **2** frequently clicked extension actions (e.g., `🔑` for 1Password/Bitwarden) immediately left of `◨•`. Pinning a third asks which existing slot to replace or leaves it in `About` / `Ctrl+K`.
- **Unified `About` tab (Permissions · Extensions · Shield):** Opening the Right Panel's `About` tab shows one tight, scannable site control card:
  - **Shield:** `Standard | Strict | Off` + live blocked log ([shield.md](shield.md#3-quiet-ux-fits-omasiums-minimal-top-bar)).
  - **Extensions on this site:** Lists installed extensions (click to open GPUI action popover) with per-site access selector (**`On click` | `This site` | `All sites`**), plus any dual-passkey-extension warning.
  - **Site permissions:** Camera, Microphone, Location, Notifications, Clipboard, Screen Share — strictly bound to `(origin, profile)` with 1-click revoke.
- **Clean address pill rule:** Keep the address pill free of static badges. Show a subtle inline indicator **only** when:
  1. **Camera, Microphone, or Screen Share is actively recording/capturing** (persistent live status dot with 1-click mute/stop), or
  2. **Shield is explicitly lowered (`Off`)** on the current host (muted cracked-shield indicator).
- **Palette-first access:** Every installed extension action and vault trigger is searchable in **`Ctrl+K` / `Ctrl+Shift+P`** even with 0 pinned icons and the Right Panel closed.

---

## 6. CLI & Lua configuration

Extension, vault, and passkey diagnostics belong to the **owner-only** section of the shared action catalog ([cli.md](cli.md)). External clients and `organize` grants receive `denied` on every command below.

```sh
# Owner-only extension lifecycle (scoped to a human profile; defaults to Main)
omasium ext list --profile Main --json
omasium ext install <store-id-or-crx-path> --profile Main
omasium ext enable|disable <ext-id> --profile Main
omasium ext pin <ext-id> --slot 1         # max 2 top-bar slots (1..2)
omasium ext unpin <ext-id>
omasium ext update --all
omasium ext remove <ext-id> --profile Main

# Native messaging & vault bridge setup diagnostics
omasium setup vault                       # checks NativeMessagingHosts, /etc/1password/custom_allowed_browsers, op/rbw/keepassxc/pass

# Passkey & WebAuthn environment diagnostic (hidraw, BlueZ/D-Bus, extension conflict check)
omasium auth passkey-check --json
```

```lua
-- ~/.config/omasium/config.lua
return {
  extensions = {
    max_topbar_pins = 2,                  -- hard cap: 0..2 slots left of ◨• (0 by default)
    pinned = {},                          -- e.g. { "aeblfdkhhhdcdjpifhhbdiojplfjncoa" } (1Password)
    read_chromium_native_hosts = true,    -- opt-in read-only fallback to ~/.config/chromium/NativeMessagingHosts
    allow_in_private = {},                -- explicit extension IDs permitted in Private windows
  },
  vault = {
    backend = "off",                      -- "off" | "1password" | "bitwarden" | "keepassxc" | "pass"
    trigger = "Ctrl+Shift+\\",            -- opens trusted GPUI exact-origin picker
    clear_clipboard_secs = 30,            -- auto-clear copied TOTP codes
  },
  passkeys = {
    warn_multiple_extensions = true,      -- flag Main World WebAuthn hook races
    hardware_host = "chrome_popup",       -- "chrome_popup" (primary) | "gpui_ctap2" (contingency fallback)
  },
}
```

---

## 7. Phase 3 Go/No-Go verification matrix

Before promoting Omasium past Phase 3 (`BWB-1443` and `BWB-1447` in [implementation.md](implementation.md#phase-3-compatibility-decisions)), record concrete pass/fail outcomes on **both x86_64 and Asahi aarch64 (16 KiB pages)**:

| Gate check | Concrete test scenario | Pass condition |
| --- | --- | --- |
| **G1 · Password manager extension lifecycle** | Install **1Password**, **Bitwarden**, and **KeePassXC-Browser** via unpacked CRX3; test native messaging, GPUI `default_popup` unlock, login autofill, profile restart, version update, disable, and remove. | Full lifecycle succeeds with crisp HiDPI GPUI popover, working `NativeMessagingHosts`, and zero crash or leaked state after removal. |
| **G2 · Extension passkeys & conflict guard** | Register and sign in on a controlled WebAuthn origin + opt-in real site via 1Password/Bitwarden MV3 `"world": "MAIN"` interception; enable a 2nd passkey extension to test conflict detection. | Registration and sign-in complete cleanly; enabling 2 passkey extensions triggers the `About` / `Archive → Extensions` warning. |
| **G3 · Hardware FIDO2 security key** | Register, sign in, cancel, enter wrong PIN (retry count visible), and select among multiple resident accounts using a physical YubiKey over `/dev/hidraw*`. | Transient Chrome-style Wayland popup (or Rust CTAP2 GPUI sheet fallback) completes every state cleanly with zero clipped dialogs. |
| **G4 · Phone hybrid QR passkey** | Pair and authenticate via phone QR (BlueZ caBLE v2) on native Wayland with host `bluetoothd`. | QR renders sharply, Bluetooth proximity handshake succeeds, sign-in completes, and cancellation cleans up cleanly. |
| **G5 · `omasium-vault` safety net** | Trigger `Ctrl+Shift+\` with `rbw` or `op`; test exact-origin fill, TOTP auto-clear, and deliberate cross-origin `<iframe>` login form. | Exact origin fills via trusted CEF input events; cross-origin iframe blocks auto-fill with explicit GPUI mismatch warning. |
| **G6 · Agent & Private isolation** | Launch an external agent worker (`app-omasium-agents.slice`) and open a Private window; focus a password input and a WebAuthn trigger in a supervised tab. | Agent workers load `0` extensions and have `0` vault/passkey access; Private windows load only explicit opt-ins; password/WebAuthn focus immediately triggers Private Step suspension. |

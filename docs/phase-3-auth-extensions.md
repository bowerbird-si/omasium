# Phase 3 · Passkeys & Extensions Compatibility Probe (Asahi ARM64 · CEF 158)

17 December 2026 · Issues: `BWB-1443`, `BWB-1447`, `BWB-1671` · Specs: [auth-extensions.md](auth-extensions.md) · [implementation.md](implementation.md#phase-3-compatibility-decisions)

Empirical hardware verification of MV3 extensions, Linux Native Messaging, WebAuthn/passkeys (Paths 1–3), and profile/agent isolation on pinned **CEF 158.0.7 / Chromium 158.0.8127.108** running on real **Asahi Linux ARM64 (16 KiB pages, Apple M1 Pro, Hyprland on native Wayland)**.

> [!IMPORTANT]
> Synthetic engine probes do **not** substitute for real vendor extensions or interactive hardware taps. Every G1–G6 gate below separates what was **empirically proven in CEF 158** from what remains **`untested`** (real 1Password/Bitwarden/KeePassXC-Browser CRX3 installs, physical FIDO2 key touch/PIN, interactive phone QR pairing, `op`/`rbw` binaries, and the x86_64 target).

---

## 1. Environment, build inputs & reproducibility

Recorded on `2026-12-17T13:40:49Z` via [scripts/auth-probe](../scripts/auth-probe) against [auth_probe.rs](../crates/omasium/src/bin/omasium-cef/auth_probe.rs) and deterministic local fixtures under [fixtures/auth-probe/](../fixtures/auth-probe/).

| Field | Observed value |
| --- | --- |
| Machine / CPU | Apple M1 Pro (`aarch64`), `16384`-byte pages (16 KiB) |
| OS & kernel | Arch Linux ARM · `Linux 7.3.0-11-1-ARCH aarch64` |
| Compositor & GPU | Hyprland (`WAYLAND_DISPLAY=wayland-1`, `DISPLAY=:0`) · Wayland Ozone + Vulkan/Aurora |
| Rust toolchain | `rustc 1.100.1 (20ddd0171 2026-11-25) (Arch Linux rust 1:1.100.1-1.1)` |
| Pinned CEF / Chromium | `CEF 158.0.7` (API `15800`, `cef` / `cef-dll-sys` `158.1.1+158.0.7`) · `Chromium 158.0.8127.108` |
| `Cargo.lock` SHA-256 | `0fe8be2c8831adaaffc63471f1b690c9bad9ca893da7241dff19386ea5575841` |
| `passkey-login.html` SHA-256 | `71fc147012a6cf50828aba7edf55afeda7b4b1c452f050dd3630a02b8f8b03b9` |
| `ext-vault-sim` ID (deterministic) | `elgpfapolkelpdjbclojcmcphefljcek` |
| `ext-passkey-conflict` ID (deterministic) | `gkoleaiakiefjffijmigmpabmbfoheof` |

### Reproduce locally

```sh
# Build using a pre-unpacked CEF 158 tree (avoids re-downloading 416 MiB)
CEF_PATH=/home/ruttydm/Projects/omarchy-browser/target/cef \
  cargo build --locked --features cef -j 1

# Run all 18 automated probe cases and capture JSON report
./scripts/auth-probe --no-build

# Or invoke any single case directly
./target/debug/omasium-cef --probe-auth ext-lifecycle --json
./target/debug/omasium-cef --probe-auth host-audit --json
```

---

## 2. Phase 3 Go/No-Go Matrix (`G1–G6`) on Asahi ARM64

| Gate | Scope tested in this run | Status on Asahi ARM64 | Concrete evidence & remaining gaps |
| --- | --- | --- | --- |
| **G1 · Password manager extension lifecycle** | Synthetic MV3 `ext-vault-sim` in CEF 158 Alloy OSR: service worker, `"world": "MAIN"` + `"world": "ISOLATED"`, `chrome.storage.local` persistence across helper restart, `chrome.runtime.connectNative` stdio echo host, secondary OSR `default_popup` render (`360×240`), programmatic popups (`chrome.action.openPopup` & `chrome.windows.create`). | **Engine proven / Vendor CRX3 untested** | MV3 SW, storage restart persistence, Native Messaging round-trip, and secondary OSR `chrome-extension://<id>/popup.html` all passed (`exit=0`, `ok=true`). **Three real CEF 158 gaps/quirks discovered** (§3–§4). Real 1Password, Bitwarden, and KeePassXC-Browser CRX3 packages remain `untested` on this machine. |
| **G2 · Extension passkeys & conflict guard** | Path 1 `navigator.credentials.create()` / `.get()` via `"world": "MAIN"` in Alloy OSR + password/TOTP form autofill; dual-extension conflict with `ext-passkey-conflict` in both CLI load orders (`vault-first` and `conflict-first`) + static manifest/script conflict detector. | **Synthetic pass / Real RP & vendor untested** | Single-extension `create()` & `get()` round-trip and autofill passed cleanly. Dual-extension probe proved **Chromium runs `"world": "MAIN"` scripts in lexicographical Extension ID order**, not CLI load order — causing silent shadowing regardless of install order. Static manifest+script detector flagged the conflict in both runs. Real vendor extension + real RP remains `untested`. |
| **G3 · Hardware FIDO2 security key** | Native Chromium WebAuthn (`create()` and `get()`) in Alloy OSR (Wayland & headless) and transient `CEF_RUNTIME_STYLE_CHROME` window + read-only `/dev/hidraw*` host audit. | **Transport & UI stack active / Physical key untested** | Chromium's HID service (`hid_service.cc`) enumerated `/dev/hidraw0..2`, started `transport 0` (USB HID FIDO2) discovery, and advanced `AuthenticatorRequestDialogModel` cleanly to `kCableV2QRCode` → `kClosed` on abort. **No physical FIDO2 key is attached** (`fido_u2f_ctap_device_present: false`, existing hidraw nodes are `root:root 0600` Apple SPI keyboard/trackpad/actuator). Register/sign-in/PIN/resident-key tap remains `untested`. |
| **G4 · Phone hybrid QR passkey** | Native Chromium WebAuthn in Alloy OSR & transient Chrome-style window on Wayland (`wayland-1`) + read-only BlueZ/D-Bus audit. | **BlueZ caBLE v2 discovery & QR UI step proven / Interactive phone scan untested** | `bluetooth.service` is `active`, `org.bluez` D-Bus is ready, adapter `/org/bluez/hci0` (`F4:D4:88:7C:CA:85`) is powered on. CEF 158 started `transport 3` (caBLE v2), executed `StartScanWithFilter` / `OnStartDiscovery` (`v2_discovery.cc:452 Discovery session started.`), and entered `UI step: kCableV2QRCode` inside a mapped native Wayland window (`Passkeys & Security Keys`). Interactive phone QR scan & proximity handshake remains `untested`. |
| **G5 · `omasium-vault` safety net** | Read-only host audit of local vault CLIs (`1password`, `op`, `bitwarden`, `bw`, `rbw`, `keepassxc`, `keepassxc-cli`, `keepassxc-proxy`, `pass`, `gopass`). | **Untested (no vault binaries installed)** | All 10 vault CLI/desktop binaries are absent from `PATH` on this Asahi test host. GPUI Vault Picker & cross-origin iframe blocking are Phase 5 work. |
| **G6 · Agent & Private isolation** | Three empirical contexts: (a) same-process Incognito/Private `CefRequestContext` (`cache_path = ""`), (b) same-process second persistent `CefRequestContext` (`profile-other`), (c) separate disposable `omasium-cef` agent worker process (`--disable-extensions`). | **Pass for Incognito & Separate Agent Process / Caveat for multi-profile in one process** | Incognito context and separate agent worker process both loaded `0` extensions (`hooks_installed: []`, `create_is_native: true`, zero storage leak). **Critical finding:** a second persistent `CefRequestContext` in the **same** process DOES receive `--load-extension` extensions (storage stays isolated, code injection does not). Automatic GPUI Private Step suspension is Phase 5/11 work (`untested`). |

---

## 3. Exact CEF 158 Chrome-runtime vs Alloy-OSR Findings

Every finding below was measured directly against pinned `CEF 158.0.7` (`Chromium 158.0.8127.108`) on Asahi ARM64.

### 3.1 Exact removed / unsupported APIs (no hand-waving)

1. **Legacy CEF Extension API is completely removed in CEF 158.**
   - Absent from CEF 158 headers and `cef 158.1.1`: `cef_extension.h`, `cef_extension_handler.h`, `CefExtension`, `CefExtensionHandler`, `CefRequestContext::LoadExtension`, `DidLoadExtension`, `HasExtension`, `GetExtensions`, `GetExtension`.
   - Unpacked MV3 extensions load via Chromium's browser-process switch `--load-extension=<dir1>,<dir2>` (set in `CefApp::OnBeforeCommandLineProcessing`). `DisableLoadExtensionCommandLineSwitch` is **not** active in CEF's unbranded Chromium 158 build.
2. **In-process CDP `Extensions.loadUnpacked` is unavailable on page targets (`cdp_load_unpacked`).**
   - Calling `CefBrowserHost::SendDevToolsMessage` with `{"id": 77, "method": "Extensions.loadUnpacked", "params": {"path": "..."}}` returns:
     `{"code": -32000, "message": "Method not available."}`
   - Reason: Chromium scopes `Extensions.*` to browser-level DevTools sessions gated by unsafe extension debugging flags, not CEF's per-browser `SendDevToolsMessage`. Dynamic runtime install/uninstall without helper restart is **not** available via CEF's public API.
3. **`browser_host_create_browser_sync` fails on a freshly created custom `CefRequestContext`.**
   - Calling `browser_host_create_browser_sync` immediately after `request_context_create_context` returned `None` because Chrome-runtime `Profile` initialization is asynchronous.
   - Switching to asynchronous `browser_host_create_browser` (awaiting `LifeSpanHandler::on_after_created`) succeeded 100% reliably across all 17 CEF probe runs.
4. **`chrome.action.openPopup()` fails in Alloy OSR.**
   - Invoked from `ext-vault-sim`'s MV3 service worker, `chrome.action.openPopup()` rejected with exact error:
     `"Could not find an active browser window."`
   - Reason: Alloy OSR browsers have no Chrome Views `Browser` toolbar anchor.
5. **`chrome.windows.create({ type: "popup" })` bypasses `CefLifeSpanHandler::OnBeforePopup`.**
   - Contrary to the initial assumption in [auth-extensions.md §2.2](auth-extensions.md#22-gpui-anchored-extension-popovers-actiondefault_popup), calling `chrome.windows.create({ url: ..., type: "popup", width: 360, height: 240 })` from an MV3 service worker succeeded (`window_id: 1500299186`, `window_type: "popup"`, `tab_count: 1`) and fired **`0` events** on the active tab's `CefLifeSpanHandler::OnBeforePopup`.
   - Instead, CEF routed the newly created Chrome-style popup browser to `CefBrowserProcessHandler::GetDefaultClient()` (`default_client_browser_creations: [""]`), where `popup.js` executed normally.
6. **`CefRequestContext` isolation under `--load-extension` is process-wide for persistent profiles.**
   - Passing `--load-extension` loads extensions into **every** persistent `CefRequestContext` created in that `omasium-cef` process (`isolation_second_profile`: `zero_extensions_injected: false`, though `chrome.storage.local` and `localStorage` remained strictly separate per `cache_path`).
   - Incognito/Private `CefRequestContext` (`cache_path = ""`) automatically withholds extensions (`isolation_incognito`: `zero_extensions_injected: true`).
   - A separate `omasium-cef` worker process launched with `--disable-extensions` loads `0` extensions (`isolation_agent_worker`: `zero_extensions_injected: true`).
7. **Headless runs without Wayland/X11 require `--ozone-platform=headless`.**
   - Unsetting `WAYLAND_DISPLAY` and `DISPLAY` without passing `--ozone-platform=headless` caused CEF 158 Ozone initialization to abort with exit code `1` (`Failed to connect to Wayland display`). Passing `--ozone-platform=headless --disable-gpu` succeeded cleanly (`passkey_native_alloy_headless`, exit `0`).

### 3.2 What works reliably in CEF 158 Alloy OSR

1. **Full MV3 execution in Alloy OSR (`ext_lifecycle`):**
   - MV3 service worker started cleanly (`elgpfapolkelpdjbclojcmcphefljcek`), persisted state in `chrome.storage.local`, and responded to messages from both content scripts and popup pages.
   - `"world": "MAIN"` content scripts injected at `document_start`, intercepted `navigator.credentials.create()` and `navigator.credentials.get()`, bridged via `"world": "ISOLATED"` to the service worker, and completed passkey registration + assertion + login/TOTP form autofill.
2. **Secondary OSR `default_popup` browser in the same `CefRequestContext` (`ext_lifecycle` Step C):**
   - Spawning a second windowless `ALLOY` browser at `chrome-extension://elgpfapolkelpdjbclojcmcphefljcek/popup.html` inside the active tab's `CefRequestContext` loaded with `HTTP 200`, shared the **exact same MV3 service worker** (`sw_boot_ts` unchanged, `sw_ping_count` incremented), read `chrome.storage.local` written by the main tab, completed a `chrome.runtime.connectNative` round-trip, and painted `3` software OSR frames at `360×240` matching the exact sentinel blue pixel `#3b82f6` (`BGRA [246, 130, 59, 255]`).
   - This empirically validates [auth-extensions.md §2.2](auth-extensions.md#22-gpui-anchored-extension-popovers-actiondefault_popup)'s GPUI-anchored OSR popover design.
3. **`chrome.storage.local` survives helper process restarts (`ext_storage_persist_*`):**
   - Process 1 wrote `probe_nonce: "persist-nonce-42"` (`sw_ping_count: 1`) and exited cleanly.
   - Process 2 booted fresh on the same `--profile-dir` and read back `probe_nonce: "persist-nonce-42"`, `last_write_ts: 1797514851256`, and `sw_ping_count: 2`.
4. **Linux Native Messaging discovery path (`ext_native_msg_*`):**
   - Four isolated trials (with temporary `XDG_CONFIG_HOME` and `HOME` under `/tmp`, never modifying user config) established CEF 158's exact Linux manifest lookup:

| Manifest placement | `connectNative` result | Exact Chromium / CEF error |
| --- | --- | --- |
| `<root_cache_path>/NativeMessagingHosts/` | **Connected (`true`)** | — (round-trip echo, `argv: ["chrome-extension://elgpfapolkelpdjbclojcmcphefljcek/"]`) |
| `<root_cache_path>/profile-main/NativeMessagingHosts/` | Failed (`false`) | `"Specified native messaging host not found."` |
| `$XDG_CONFIG_HOME/chromium/NativeMessagingHosts/` | Failed (`false`) | `"Specified native messaging host not found."` |
| None | Failed (`false`) | `"Specified native messaging host not found."` |

   - Because CEF overrides Chromium's `DIR_USER_DATA` to `CefSettings.root_cache_path`, Chromium looks **only** in `<root_cache_path>/NativeMessagingHosts/` (and system `/etc/chromium/native-messaging-hosts/`), **not** `~/.config/chromium/NativeMessagingHosts/` and **not** the per-profile `cache_path` subdirectory.
5. **Dual passkey extension `"world": "MAIN"` conflict behavior (`passkey_conflict_*`):**
   - In **both** `--load-extension=ext-vault-sim,ext-passkey-conflict` (`vault-first`) and `--load-extension=ext-passkey-conflict,ext-vault-sim` (`conflict-first`), Chromium executed `ext-vault-sim` (`elgpf...`) at `order: 0` and `ext-passkey-conflict` (`gkole...`) at `order: 1`.
   - `ext-passkey-conflict` always won both `create()` and `get()` and silently shadowed `ext-vault-sim` (`shadowed_provider: "ext-vault-sim"`).
   - Implication: Chromium injects `"world": "MAIN"` content scripts in **lexicographical Extension ID order**, making dual-extension conflicts deterministic silent lockouts (e.g., Bitwarden `nngc...` will always shadow 1Password `aebl...` regardless of install order).
6. **Native Chromium WebAuthn in Alloy OSR vs transient `CEF_RUNTIME_STYLE_CHROME` on Wayland (`passkey_native_*`):**
   - **Surprise positive finding:** On CEF 158 Chrome runtime + Wayland (`wayland-1`), triggering `navigator.credentials.create()` or `.get()` directly inside an **Alloy OSR** browser (`passkey_native_alloy`) did **not** crash or silently fail. Chromium's WebAuthn stack:
     - Enumerated `/dev/hidraw*` (`hid_service.cc`) and started USB HID discovery (`transport 0`),
     - Connected to `org.bluez` `/org/bluez/hci0` and started caBLE v2 BLE scanning (`transport 3`, `v2_discovery.cc:452 Discovery session started.`),
     - Advanced `AuthenticatorRequestDialogModel` to **`UI step: kCableV2QRCode`**,
     - Mapped a real native Wayland window in Hyprland titled **`"Passkeys & Security Keys"`** (`xwayland: false`, `mapped: true`, `hidden: false`), and
     - Closed cleanly (`UI step: kClosed`, `DOMException: AbortError`, BlueZ `Discovering: false`) when aborted.
   - **Hyprland layout defect in Alloy OSR:** Because an Alloy OSR browser has `parent_window = 0`, Chromium maps `"Passkeys & Security Keys"` as an **unparented, tiled (`floating: false`) Wayland window with empty `class: ""`**, which Hyprland stretched into an `845×1061` tile rather than a centered floating modal.
   - **Alloy OSR + transient `CEF_RUNTIME_STYLE_CHROME` coexistence (`passkey_native_chrome_*`):** Confirmed that a windowless `ALLOY` browser (`paint_count: 2`) and a windowed `CHROME` browser (`runtime_style: "CHROME"`) **coexist cleanly in the same `omasium-cef` process and `CefRequestContext`** under both default Ozone (auto-selected Wayland) and explicit `--ozone-platform=wayland`, reaching the exact same `UI step: kCableV2QRCode` → `kClosed` lifecycle. However, the Chrome-style window also spawns full Chromium chrome (`"... - Chromium"`) and inherits ambient `CHROME_DESKTOP` (`class: "com.t3tools.T3Code"` in this test session) unless overridden.

---

## 4. Read-only Asahi Host Audit (`host_audit`)

- **HID (`hidraw`):** 3 devices present (`/dev/hidraw0` Apple SPI Keyboard, `/dev/hidraw1` Apple SPI Trackpad, `/dev/hidraw2` Apple SPI Actuator), all `root:root` mode `0600`, `user_readable: false`, `fido_u2f_ctap_usage_page: false`. No physical FIDO2 security key attached.
- **Bluetooth (`BlueZ`):** `bluetooth.service` is `active`, `org.bluez` D-Bus service is healthy, adapter `/org/bluez/hci0` is `Powered: yes`.
- **Vault CLIs / desktop apps:** None of `1password`, `op`, `bitwarden`, `bw`, `rbw`, `keepassxc`, `keepassxc-cli`, `keepassxc-proxy`, `pass`, or `gopass` are installed on this host.
- **Native Messaging directories:**
  - `~/.config/omasium/NativeMessagingHosts` and `/etc/omasium/native-messaging-hosts`: absent.
  - `~/.config/chromium/NativeMessagingHosts` and `~/.config/google-chrome/NativeMessagingHosts`: present with 3 existing host manifests (`com.anthropic.claude_code_browser_extension.json`, `com.omarchy.copy_url.json`, `com.omarchy.ytdlp.json`).
  - `/etc/chromium/native-messaging-hosts` and `/etc/opt/chrome/native-messaging-hosts`: absent.
- **1Password allowlist:** `/etc/1password/custom_allowed_browsers` does not exist.

---

## 5. Captured Reproducible Probe Run Summary

All 18 cases ran back-to-back on Asahi M1 Pro via `./scripts/auth-probe --no-build --out target/auth-probe/final-asahi-report.json` with **zero crashes, zero hangs, and zero leftover `omasium-cef` processes**.

| Probe case | Exit | Wall (ms) | Peak RSS (KiB) | Measured result |
| --- | ---: | ---: | ---: | --- |
| `host_audit` | 0 | 104 | 61,552 | `16384` B pages, Hyprland Wayland, `org.bluez` ready, 0 FIDO hidraw, 0 vault CLIs |
| `ext_lifecycle` | 0 | 1,530 | 283,872 | `ok=true` (SW + `world:MAIN` create/get + autofill + connectNative + `360×240` OSR popup `#3b82f6`) |
| `ext_storage_persist_write` | 0 | 894 | 264,272 | `ok=true` (`probe_nonce="persist-nonce-42"`, `sw_ping_count=1`) |
| `ext_storage_persist_verify` | 0 | 544 | 260,592 | `ok=true` (survived fresh helper restart; `probe_nonce="persist-nonce-42"`, `sw_ping_count=2`) |
| `ext_native_msg_root_cache` | 0 | 395 | 250,944 | `connected=true` (manifest in `<root_cache_path>/NativeMessagingHosts/`) |
| `ext_native_msg_profile_cache` | 0 | 367 | 251,984 | `connected=false` (`"Specified native messaging host not found."`) |
| `ext_native_msg_xdg_chromium` | 0 | 383 | 250,608 | `connected=false` (`"Specified native messaging host not found."`) |
| `ext_native_msg_none` | 0 | 367 | 253,008 | `connected=false` (`"Specified native messaging host not found."`) |
| `passkey_conflict_vault_first` | 0 | 366 | 251,728 | `race=true` (order: `ext-vault-sim` → `ext-passkey-conflict`; conflict won; static detector warned) |
| `passkey_conflict_conflict_first` | 0 | 382 | 252,336 | `race=true` (identical execution order `ext-vault-sim` → `ext-passkey-conflict`; ID-sorted) |
| `passkey_native_alloy` | 0 | 5,569 | 278,640 | `ALLOY`; `transport 0+3` started; `UI step: kCableV2QRCode` → `kClosed`; Wayland `"Passkeys & Security Keys"` mapped |
| `passkey_native_alloy_headless` | 0 | 5,527 | 232,496 | `ALLOY` (`--ozone-platform=headless`); `transport 0+3` started; `kCableV2QRCode` → `kClosed`; 0 Wayland windows |
| `passkey_native_chrome_default` | 0 | 2,965 | 292,576 | `ALLOY` + `CHROME` coexisted in 1 process/context; `kCableV2QRCode` → `kClosed`; native Wayland (`xwayland=false`) |
| `passkey_native_chrome_wayland` | 0 | 2,976 | 292,480 | Explicit `--ozone-platform=wayland`; identical `ALLOY` + `CHROME` coexistence & `kCableV2QRCode` → `kClosed` |
| `isolation_incognito` | 0 | 1,588 | 265,936 | `zero_ext=true`, `zero_local_storage_leak=true`, `chrome_storage_leaked=false` |
| `isolation_second_profile` | 0 | 735 | 269,552 | `zero_ext=false` (`--load-extension` leaked into sibling persistent context), storage isolated (`chrome_storage_leaked=false`) |
| `isolation_agent_worker` | 0 | 1,367 | 260,912 | `zero_ext=true`, `zero_local_storage_leak=true`, `chrome_storage_leaked=false` |
| `cdp_load_unpacked` | 0 | 213 | 248,384 | `supported=false` (`code: -32000, message: "Method not available."`) |

### Representative captured JSON excerpts

```json
{
  "ext_lifecycle_summary": {
    "main_browser_runtime_style": "ALLOY",
    "step_a_create": {
      "id": "omasium-pk-localhost-mxrlxirq",
      "provider": "ext-vault-sim",
      "stored_in_sw": true
    },
    "step_b_native_messaging": {
      "ok": true,
      "host": "com.omasium.auth_probe_echo",
      "argv": ["chrome-extension://elgpfapolkelpdjbclojcmcphefljcek/"]
    },
    "step_c_secondary_osr_popup": {
      "runtime_style": "ALLOY",
      "load_http_status": 200,
      "paint_count": 3,
      "painted_extent": [360, 240],
      "sentinel_blue_matched": true,
      "sample_bgra_0_0": [246, 130, 59, 255]
    },
    "step_d_programmatic_popups": {
      "action_open_popup": { "ok": false, "error": "Could not find an active browser window." },
      "windows_create_popup": { "ok": true, "window_id": 1500299186, "window_type": "popup", "tab_count": 1 },
      "on_before_popup_events": [],
      "default_client_browser_creations": [""]
    }
  }
}
```

```json
{
  "passkey_native_alloy_wayland_dialog": {
    "browser_runtime_style": "ALLOY",
    "hyprland_own_windows": [
      {
        "label": "alloy_during_create",
        "window_count": 1,
        "windows": [
          {
            "title": "Passkeys & Security Keys",
            "initialTitle": "Passkeys & Security Keys",
            "class": "",
            "mapped": true,
            "floating": false,
            "xwayland": false,
            "size": [845, 1061]
          }
        ]
      }
    ],
    "fido_ui_transitions": [
      "Discovery started for transport 3",
      "Discovery started for transport 0",
      "Transport availability checks done",
      "UI step: kCableV2QRCode",
      "UI step: kClosed"
    ],
    "abort_outcome": {
      "status": "rejected",
      "elapsed_ms": 2501,
      "error_name": "AbortError"
    }
  }
}
```

---

## 6. Concrete Recommendations for Phase 5 (and Phase 7)

1. **Keep Tier 1 GPUI Extension Host — launch unpacked CRX3 via `--load-extension`, and isolate profiles by `omasium-cef` process (not just `CefRequestContext`).**
   - Because CEF 158 removed `CefRequestContext::LoadExtension` and `--load-extension` applies to every persistent `CefRequestContext` in the browser process, **per-profile extension sets (`Main` vs `Studio`, Phase 7)** require one `omasium-cef` browser process per active persistent profile (which also matches Omasium's single-writer profile model and clean restart semantics when installing/removing extensions).
   - **Private windows** safely share the human profile's `omasium-cef` process via an incognito `CefRequestContext` (`cache_path = ""`), which automatically withholds extensions by default.
   - **External agent workers** (`G6`) **must** remain in separate `omasium-cef` processes launched with `--disable-extensions` and an isolated `root_cache_path`.
2. **Project Linux `NativeMessagingHosts` manifests into `<root_cache_path>/NativeMessagingHosts/`.**
   - Since CEF 158 ignores `~/.config/chromium/NativeMessagingHosts/` and `<profile_cache_path>/NativeMessagingHosts/`, `omasium-cef` startup (and `omasium setup vault`) must sync/symlink resolved `.json` manifests from `~/.config/omasium/NativeMessagingHosts/`, `/etc/omasium/native-messaging-hosts/`, and opt-in `~/.config/chromium/NativeMessagingHosts/` into `<root_cache_path>/NativeMessagingHosts/` before extension activation.
3. **Render `action.default_popup` via secondary Alloy OSR `CefBrowser` AND handle `CefBrowserProcessHandler::GetDefaultClient()` for `chrome.windows.create({ type: "popup" })`.**
   - Opening `chrome-extension://<id>/<action.default_popup>` in a secondary Alloy OSR browser inside the same `CefRequestContext` works natively (proven in `ext_lifecycle` Step C).
   - Do **not** rely on `chrome.action.openPopup()` (fails in Alloy OSR) or expect `chrome.windows.create({ type: "popup" })` to hit `CefLifeSpanHandler::OnBeforePopup`. Instead, implement `CefBrowserProcessHandler::GetDefaultClient()` so extension-spawned unlock popups (e.g., 1Password / Bitwarden) are observed and either re-hosted into the GPUI popover or styled cleanly via Wayland floating rules.
4. **Ship the static `"world": "MAIN"` passkey conflict detector in Phase 5 (`About` + `Archive → Extensions`).**
   - Because Chromium executes Main World scripts in lexicographical Extension ID order, enabling two passkey extensions deterministically locks out whichever provider has the smaller ID. Scanning unpacked manifests (`world == "MAIN"`) + script contents (`navigator.credentials`) reliably catches conflicts before a user ever hits a login page.
5. **Simplify Path 2 Linux passkeys on Wayland — native Alloy OSR already drives Chromium's `"Passkeys & Security Keys"` dialog (USB HID + BlueZ caBLE v2 QR).**
   - Contrary to pre-Phase-3 fears of complete Alloy OSR WebAuthn breakage, CEF 158 Alloy OSR natively runs both `hidraw` FIDO2 (`transport 0`) and BlueZ caBLE v2 QR (`transport 3`) and maps Chromium's real `"Passkeys & Security Keys"` Wayland dialog directly — **no redundant full Chromium browser window is required** just to display the WebAuthn sheet!
   - Phase 5/6 action item: pass an explicit app class (or pair with an Omarchy/Hyprland `windowrule` matching `title:^(Passkeys & Security Keys)$` -> `float, center`) so Hyprland floats the dialog cleanly instead of tiling it at `845×1061`, and complete manual acceptance on a physical FIDO2 key (`G3`) + phone QR scan (`G4`) + `x86_64` before lifting the daily-use gate.
6. **Keep `omasium-vault` (`G5`) as the Phase 5 zero-extension fallback.**
   - Until real vendor CRX3 testing against 1Password, Bitwarden, and KeePassXC-Browser closes the remaining `G1` vendor gap on both `aarch64` and `x86_64`, `omasium-vault` remains a high-value safety net for terminal-first Omarchy users.

const SW_BOOT_TS = Date.now();
const NATIVE_HOST_NAME = "com.omasium.auth_probe_echo";

function nativeEcho(payload) {
  return new Promise((resolve) => {
    let settled = false;
    let port;
    try {
      port = chrome.runtime.connectNative(NATIVE_HOST_NAME);
    } catch (err) {
      resolve({
        ok: false,
        stage: "connectNative_throw",
        error: err && err.message ? err.message : String(err),
      });
      return;
    }
    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        try { port.disconnect(); } catch (_) {}
        resolve({ ok: false, stage: "timeout", error: "native host reply timeout" });
      }
    }, 4500);

    port.onMessage.addListener((reply) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        try { port.disconnect(); } catch (_) {}
        resolve({ ok: true, reply });
      }
    });

    port.onDisconnect.addListener(() => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        const lastErr = chrome.runtime.lastError ? chrome.runtime.lastError.message : "disconnected_without_reply";
        resolve({ ok: false, stage: "onDisconnect", error: lastErr });
      }
    });

    try {
      port.postMessage({
        op: "echo",
        extension_id: chrome.runtime.id,
        nonce: payload?.nonce || "none",
        tag: payload?.tag || "sw",
      });
    } catch (err) {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        resolve({
          ok: false,
          stage: "postMessage_throw",
          error: err && err.message ? err.message : String(err),
        });
      }
    }
  });
}

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  (async () => {
    try {
      switch (msg.type) {
        case "ping": {
          const prev = await chrome.storage.local.get(["sw_ping_count"]);
          const count = (prev.sw_ping_count || 0) + 1;
          await chrome.storage.local.set({ sw_ping_count: count });
          sendResponse({
            ok: true,
            extension_id: chrome.runtime.id,
            sw_boot_ts: SW_BOOT_TS,
            sw_ping_count: count,
            sender_url: sender?.url || null,
            sender_tab_id: sender?.tab?.id ?? null,
          });
          return;
        }
        case "storage_write": {
          const key = String(msg.payload?.key || "probe_nonce");
          const value = msg.payload?.value ?? null;
          await chrome.storage.local.set({ [key]: value, last_write_ts: Date.now() });
          sendResponse({ ok: true, key, value });
          return;
        }
        case "storage_read": {
          const data = await chrome.storage.local.get(null);
          sendResponse({ ok: true, data });
          return;
        }
        case "passkey_create": {
          const rpId = String(msg.payload?.rpId || "localhost");
          const userName = String(msg.payload?.userName || "alice@localhost");
          const credId = "omasium-pk-" + rpId + "-" + Date.now().toString(36);
          const stored = await chrome.storage.local.get(["passkeys"]);
          const map = stored.passkeys || {};
          map[rpId] = { id: credId, rpId, userName, signCount: 0, createdAt: Date.now() };
          await chrome.storage.local.set({ passkeys: map });
          sendResponse({
            ok: true,
            credential: map[rpId],
          });
          return;
        }
        case "passkey_get": {
          const rpId = String(msg.payload?.rpId || "localhost");
          const stored = await chrome.storage.local.get(["passkeys"]);
          const map = stored.passkeys || {};
          const entry = map[rpId] || { id: "omasium-pk-fallback-" + rpId, rpId, userName: "alice@localhost", signCount: 0 };
          entry.signCount = (entry.signCount || 0) + 1;
          map[rpId] = entry;
          await chrome.storage.local.set({ passkeys: map });
          sendResponse({
            ok: true,
            credential: entry,
          });
          return;
        }
        case "native_echo": {
          const res = await nativeEcho(msg.payload || {});
          sendResponse(res);
          return;
        }
        case "open_action_popup": {
          try {
            if (!chrome.action || typeof chrome.action.openPopup !== "function") {
              sendResponse({ ok: false, error: "chrome.action.openPopup unavailable" });
              return;
            }
            await chrome.action.openPopup();
            sendResponse({ ok: true });
          } catch (err) {
            sendResponse({ ok: false, error: err && err.message ? err.message : String(err) });
          }
          return;
        }
        case "create_popup_window": {
          try {
            if (!chrome.windows || typeof chrome.windows.create !== "function") {
              sendResponse({ ok: false, error: "chrome.windows.create unavailable" });
              return;
            }
            const win = await chrome.windows.create({
              url: chrome.runtime.getURL("popup.html?source=windows_create"),
              type: "popup",
              width: 360,
              height: 240,
            });
            sendResponse({
              ok: true,
              window_id: win?.id ?? null,
              window_type: win?.type ?? null,
              tab_count: win?.tabs?.length ?? 0,
            });
          } catch (err) {
            sendResponse({ ok: false, error: err && err.message ? err.message : String(err) });
          }
          return;
        }
        default:
          sendResponse({ ok: false, error: "unknown_message_type:" + String(msg.type) });
      }
    } catch (err) {
      sendResponse({ ok: false, error: err && err.message ? err.message : String(err) });
    }
  })();
  return true;
});

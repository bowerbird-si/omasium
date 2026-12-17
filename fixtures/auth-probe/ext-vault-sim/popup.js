(async function () {
  const params = new URLSearchParams(location.search);
  const runNative = params.get("native") === "1";
  const nonce = params.get("nonce") || "popup-nonce";
  const statusEl = document.getElementById("status");

  const result = {
    ok: false,
    url: location.href,
    extension_id: typeof chrome !== "undefined" && chrome.runtime ? chrome.runtime.id : null,
    sw_ping: null,
    storage_before: null,
    storage_after: null,
    native_messaging: null,
  };

  try {
    result.sw_ping = await chrome.runtime.sendMessage({ type: "ping" });
    result.storage_before = await chrome.storage.local.get(null);
    await chrome.storage.local.set({ popup_last_nonce: nonce });
    result.storage_after = await chrome.storage.local.get(["popup_last_nonce", "probe_nonce"]);
    if (runNative) {
      result.native_messaging = await chrome.runtime.sendMessage({
        type: "native_echo",
        payload: { nonce, tag: "from-popup" },
      });
    }
    result.ok = Boolean(
      result.extension_id === "elgpfapolkelpdjbclojcmcphefljcek" &&
      result.sw_ping?.ok &&
      result.storage_after?.popup_last_nonce === nonce &&
      (!runNative || (result.native_messaging?.ok && result.native_messaging?.reply?.echo?.nonce === nonce))
    );
  } catch (err) {
    result.error = err && err.message ? err.message : String(err);
  }

  statusEl.textContent = JSON.stringify(result, null, 2);
  // Sentinel paint color: #3b82f6 (RGB 0x3b, 0x82, 0xf6 -> BGRA [0xf6, 0x82, 0x3b, 0xff])
  document.documentElement.style.background = result.ok ? "#3b82f6" : "#ef4444";
  document.body.style.background = result.ok ? "#3b82f6" : "#ef4444";
  console.log("OMASIUM_POPUP_PROBE:" + JSON.stringify(result));
  document.title = result.ok ? "omasium:popup:ready" : "omasium:popup:failed";
})();

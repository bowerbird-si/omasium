(function () {
  function setInputValue(el, value) {
    if (!el) return false;
    el.focus();
    el.value = value;
    el.dispatchEvent(new Event("input", { bubbles: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
    return true;
  }

  window.addEventListener("message", (ev) => {
    if (ev.source !== window || !ev.data || ev.data.channel !== "omasium-vault-sim-req") {
      return;
    }
    const { reqId, type, payload } = ev.data;
    if (type === "autofill_login") {
      const okUser = setInputValue(document.getElementById("username"), payload?.username || "");
      const okPass = setInputValue(document.getElementById("password"), payload?.password || "");
      const okTotp = setInputValue(document.getElementById("totp"), payload?.totp || "");
      window.postMessage(
        {
          channel: "omasium-vault-sim-res",
          reqId,
          response: { ok: okUser && okPass && okTotp, filled: { okUser, okPass, okTotp } },
        },
        "*"
      );
      return;
    }

    try {
      chrome.runtime.sendMessage({ type, payload }, (response) => {
        const lastErr = chrome.runtime.lastError ? chrome.runtime.lastError.message : null;
        window.postMessage(
          {
            channel: "omasium-vault-sim-res",
            reqId,
            response: lastErr ? { ok: false, error: lastErr } : response,
          },
          "*"
        );
      });
    } catch (err) {
      window.postMessage(
        {
          channel: "omasium-vault-sim-res",
          reqId,
          response: { ok: false, error: err && err.message ? err.message : String(err) },
        },
        "*"
      );
    }
  });
})();

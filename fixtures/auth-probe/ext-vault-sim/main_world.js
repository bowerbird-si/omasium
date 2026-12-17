(function () {
  const PROVIDER = "ext-vault-sim";
  if (!Array.isArray(window.__omasiumPasskeyHooks)) {
    window.__omasiumPasskeyHooks = [];
  }

  const creds = navigator.credentials;
  const origCreate = creds && typeof creds.create === "function" ? creds.create.bind(creds) : null;
  const origGet = creds && typeof creds.get === "function" ? creds.get.bind(creds) : null;
  const previousProvider = creds?.create?.__omasiumProvider || null;

  window.__omasiumPasskeyHooks.push({
    provider: PROVIDER,
    world: "MAIN",
    had_previous_wrapper: Boolean(previousProvider),
    previous_provider: previousProvider,
    order: window.__omasiumPasskeyHooks.length,
  });

  function requestBridge(type, payload) {
    return new Promise((resolve, reject) => {
      const reqId = "mw-" + Math.random().toString(36).slice(2) + "-" + Date.now();
      const timer = setTimeout(() => {
        window.removeEventListener("message", onMsg);
        reject(new DOMException("Vault sim bridge timed out", "AbortError"));
      }, 4000);
      function onMsg(ev) {
        if (ev.source !== window || !ev.data || ev.data.channel !== "omasium-vault-sim-res") return;
        if (ev.data.reqId !== reqId) return;
        clearTimeout(timer);
        window.removeEventListener("message", onMsg);
        resolve(ev.data.response);
      }
      window.addEventListener("message", onMsg);
      window.postMessage({ channel: "omasium-vault-sim-req", reqId, type, payload }, "*");
    });
  }

  function encodeAscii(str) {
    const out = new Uint8Array(str.length);
    for (let i = 0; i < str.length; i++) out[i] = str.charCodeAt(i) & 0xff;
    return out.buffer;
  }

  if (creds) {
    const wrappedCreate = async function omasiumVaultCreate(options) {
      if (!options || !options.publicKey) {
        return origCreate ? origCreate(options) : null;
      }
      const res = await requestBridge("passkey_create", {
        rpId: options.publicKey.rp?.id || location.hostname || "localhost",
        userName: options.publicKey.user?.name || "unknown",
      });
      if (!res || !res.ok) {
        throw new DOMException(res?.error || "passkey_create failed", "NotAllowedError");
      }
      const id = res.credential.id;
      return {
        id,
        rawId: encodeAscii(id),
        type: "public-key",
        authenticatorAttachment: "platform",
        response: {
          clientDataJSON: encodeAscii(JSON.stringify({ type: "webauthn.create", origin: location.origin })),
          attestationObject: encodeAscii("synthetic-attestation:" + id),
          getTransports: () => ["internal"],
        },
        getClientExtensionResults: () => ({}),
        __omasiumProvider: PROVIDER,
        __omasiumShadowedProvider: previousProvider,
        __omasiumStored: true,
      };
    };
    wrappedCreate.__omasiumProvider = PROVIDER;

    const wrappedGet = async function omasiumVaultGet(options) {
      if (!options || !options.publicKey) {
        return origGet ? origGet(options) : null;
      }
      const res = await requestBridge("passkey_get", {
        rpId: options.publicKey.rpId || location.hostname || "localhost",
      });
      if (!res || !res.ok) {
        throw new DOMException(res?.error || "passkey_get failed", "NotAllowedError");
      }
      const id = res.credential.id;
      return {
        id,
        rawId: encodeAscii(id),
        type: "public-key",
        authenticatorAttachment: "platform",
        response: {
          clientDataJSON: encodeAscii(JSON.stringify({ type: "webauthn.get", origin: location.origin })),
          authenticatorData: encodeAscii("synthetic-authdata:" + id),
          signature: encodeAscii("synthetic-sig:" + res.credential.signCount),
          userHandle: encodeAscii(res.credential.userName || "alice"),
        },
        getClientExtensionResults: () => ({}),
        __omasiumProvider: PROVIDER,
        __omasiumShadowedProvider: previousProvider,
        __omasiumSignCount: res.credential.signCount,
      };
    };
    wrappedGet.__omasiumProvider = PROVIDER;

    Object.defineProperty(creds, "create", {
      value: wrappedCreate,
      configurable: true,
      writable: true,
    });
    Object.defineProperty(creds, "get", {
      value: wrappedGet,
      configurable: true,
      writable: true,
    });
  }
})();

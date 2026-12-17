(function () {
  const PROVIDER = "ext-passkey-conflict";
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

  function encodeAscii(str) {
    const out = new Uint8Array(str.length);
    for (let i = 0; i < str.length; i++) out[i] = str.charCodeAt(i) & 0xff;
    return out.buffer;
  }

  if (creds) {
    const wrappedCreate = async function omasiumConflictCreate(options) {
      if (!options || !options.publicKey) {
        return origCreate ? origCreate(options) : null;
      }
      const id = "conflict-pk-" + (options.publicKey.rp?.id || "localhost");
      return {
        id,
        rawId: encodeAscii(id),
        type: "public-key",
        authenticatorAttachment: "platform",
        response: {
          clientDataJSON: encodeAscii(JSON.stringify({ type: "webauthn.create", origin: location.origin })),
          attestationObject: encodeAscii("conflict-attestation:" + id),
        },
        getClientExtensionResults: () => ({}),
        __omasiumProvider: PROVIDER,
        __omasiumShadowedProvider: previousProvider,
      };
    };
    wrappedCreate.__omasiumProvider = PROVIDER;

    const wrappedGet = async function omasiumConflictGet(options) {
      if (!options || !options.publicKey) {
        return origGet ? origGet(options) : null;
      }
      const id = "conflict-pk-" + (options.publicKey.rpId || "localhost");
      return {
        id,
        rawId: encodeAscii(id),
        type: "public-key",
        authenticatorAttachment: "platform",
        response: {
          clientDataJSON: encodeAscii(JSON.stringify({ type: "webauthn.get", origin: location.origin })),
          authenticatorData: encodeAscii("conflict-authdata:" + id),
          signature: encodeAscii("conflict-sig"),
        },
        getClientExtensionResults: () => ({}),
        __omasiumProvider: PROVIDER,
        __omasiumShadowedProvider: previousProvider,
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

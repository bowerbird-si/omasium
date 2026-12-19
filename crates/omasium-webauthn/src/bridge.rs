//! Document-start V8/JS WebAuthn interceptor shim and typed IPC wire envelopes
//! (`BWB-1691`, `docs/auth-extensions.md` §4.2).
//!
//! `omasium-cef` injects [`webauthn_bridge_js()`] during V8 context creation
//! (before any page script executes, immune to page CSP).
//!
//! Guarantees:
//! - Intercepts ONLY `navigator.credentials.create({ publicKey })` and
//!   `navigator.credentials.get({ publicKey })`.
//! - Passes non-WebAuthn calls (`password`, `federated`, `otp`, missing `publicKey`)
//!   straight through to the original native `CredentialsContainer` methods untouched.
//! - Never trusts or sends page-supplied origin as authoritative (browser process
//!   reads committed `frame.url()` independently).
//! - Supports clean `"Use Chromium dialog…"` fallback passthrough (`action: "fallback_chromium"`)
//!   that replays the untouched original JS `options` object into Chromium's native dialog.

use crate::error::WebAuthnError;
use crate::types::WebAuthnResponse;
use serde::{Deserialize, Serialize};

/// Default JS global bridge object exposed by `omasium-cef` via V8 native bindings.
pub const DEFAULT_BRIDGE_GLOBAL: &str = "__omasiumWebAuthnBridge";

/// Configuration for generating a customized document-start WebAuthn JS shim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebAuthnBridgeConfig {
    /// Name of the native V8 bridge object on `globalThis` (default `__omasiumWebAuthnBridge`).
    pub bridge_global: String,
    /// Whether `"Use Chromium dialog…"` fallback passthrough is permitted.
    pub allow_chromium_fallback: bool,
}

impl Default for WebAuthnBridgeConfig {
    fn default() -> Self {
        Self {
            bridge_global: DEFAULT_BRIDGE_GLOBAL.to_owned(),
            allow_chromium_fallback: true,
        }
    }
}

/// Operation discriminator sent over the renderer -> browser-process IPC channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeOperationKind {
    Create,
    Get,
}

/// Message sent from the injected JS shim to `omasium-cef` when a page invokes
/// `navigator.credentials.create({ publicKey })` or `.get({ publicKey })`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeInvokeMessage {
    pub ceremony_id: String,
    pub kind: BridgeOperationKind,
    pub public_key: serde_json::Value,
}

/// Cancellation message sent when a page aborts `options.signal`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeCancelMessage {
    pub ceremony_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Reply returned from the browser process back to the injected JS shim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BridgeReplyMessage {
    /// Native GPUI Passkey Modal succeeded with a W3C credential response.
    Complete { credential: WebAuthnResponse },
    /// Replay the untouched original call
    /// through Chromium's built-in `CredentialsContainer.prototype.create/get`.
    FallbackChromium,
    /// Ceremony failed, timed out, or was cancelled (`DOMException(message, name)`).
    Error { name: String, message: String },
}

impl BridgeReplyMessage {
    /// Construct a spec-compliant `DOMException` reply from a [`WebAuthnError`].
    #[must_use]
    pub fn from_error(err: &WebAuthnError) -> Self {
        Self::Error {
            name: err.dom_exception_name().to_owned(),
            message: err.to_string(),
        }
    }
}

const WEBAUTHN_BRIDGE_JS_DEFAULT: &str = r#"(function omasiumWebAuthnBootstrap() {
  "use strict";
  const INSTALLED_SYM = Symbol.for("omasium.webauthn.installed");
  if (globalThis[INSTALLED_SYM]) {
    return;
  }
  const proto = globalThis.CredentialsContainer && globalThis.CredentialsContainer.prototype;
  if (!proto || typeof proto.create !== "function" || typeof proto.get !== "function") {
    return;
  }

  Object.defineProperty(globalThis, INSTALLED_SYM, {
    value: true,
    configurable: false,
    enumerable: false,
    writable: false,
  });

  const BRIDGE_GLOBAL = "__omasiumWebAuthnBridge";
  const ALLOW_CHROMIUM_FALLBACK = true;
  const origCreate = proto.create;
  const origGet = proto.get;
  let seq = 0;

  function toUint8Array(buf) {
    if (buf instanceof ArrayBuffer) {
      return new Uint8Array(buf);
    }
    if (ArrayBuffer.isView(buf)) {
      return new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
    }
    return null;
  }

  function encodeBase64Url(buf) {
    const bytes = toUint8Array(buf);
    if (!bytes) {
      return buf;
    }
    let binary = "";
    for (let i = 0; i < bytes.length; i += 1) {
      binary += String.fromCharCode(bytes[i]);
    }
    return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
  }

  function decodeBase64Url(str) {
    if (typeof str !== "string") {
      return new ArrayBuffer(0);
    }
    const norm = str.replace(/-/g, "+").replace(/_/g, "/");
    const padLen = (4 - (norm.length % 4)) % 4;
    const binary = atob(norm + "=".repeat(padLen));
    const out = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) {
      out[i] = binary.charCodeAt(i);
    }
    return out.buffer;
  }

  function serializeValue(value) {
    if (value === null || value === undefined) {
      return value;
    }
    if (value instanceof ArrayBuffer || ArrayBuffer.isView(value)) {
      return encodeBase64Url(value);
    }
    if (Array.isArray(value)) {
      return value.map(serializeValue);
    }
    if (typeof value === "object") {
      const out = {};
      for (const key of Object.keys(value)) {
        if (value[key] !== undefined) {
          out[key] = serializeValue(value[key]);
        }
      }
      return out;
    }
    return value;
  }

  function buildCredential(kind, json) {
    const cred = json && json.credential ? json.credential : json;
    const rawId = decodeBase64Url(cred.rawId || cred.id);
    const extResults = cred.clientExtensionResults || {};
    let responseObj;

    if (kind === "create") {
      const r = cred.response || {};
      const clientDataJSON = decodeBase64Url(r.clientDataJSON);
      const attestationObject = decodeBase64Url(r.attestationObject);
      const transports = Array.isArray(r.transports) ? r.transports.slice() : [];
      const authData = r.authenticatorData ? decodeBase64Url(r.authenticatorData) : null;
      const pubKey = r.publicKey ? decodeBase64Url(r.publicKey) : null;
      const pubKeyAlg = typeof r.publicKeyAlgorithm === "number" ? r.publicKeyAlgorithm : -7;
      responseObj = {
        clientDataJSON,
        attestationObject,
        getTransports() {
          return transports.slice();
        },
        getAuthenticatorData() {
          return authData;
        },
        getPublicKey() {
          return pubKey;
        },
        getPublicKeyAlgorithm() {
          return pubKeyAlg;
        },
      };
      if (globalThis.AuthenticatorAttestationResponse) {
        try {
          Object.setPrototypeOf(responseObj, globalThis.AuthenticatorAttestationResponse.prototype);
        } catch (_) {}
      }
    } else {
      const r = cred.response || {};
      responseObj = {
        clientDataJSON: decodeBase64Url(r.clientDataJSON),
        authenticatorData: decodeBase64Url(r.authenticatorData),
        signature: decodeBase64Url(r.signature),
        userHandle: r.userHandle ? decodeBase64Url(r.userHandle) : null,
      };
      if (globalThis.AuthenticatorAssertionResponse) {
        try {
          Object.setPrototypeOf(responseObj, globalThis.AuthenticatorAssertionResponse.prototype);
        } catch (_) {}
      }
    }

    const result = {
      id: cred.id,
      rawId,
      type: cred.type || "public-key",
      authenticatorAttachment: cred.authenticatorAttachment || null,
      response: responseObj,
      getClientExtensionResults() {
        return Object.assign({}, extResults);
      },
      toJSON() {
        return cred;
      },
    };
    if (globalThis.PublicKeyCredential) {
      try {
        Object.setPrototypeOf(result, globalThis.PublicKeyCredential.prototype);
      } catch (_) {}
    }
    return result;
  }

  function invokeNative(container, kind, options, origFn) {
    // Pass non-WebAuthn credentials (password, federated, otp, etc.) through untouched.
    if (!options || typeof options !== "object" || !options.publicKey) {
      return origFn.call(container, options);
    }

    const bridge = globalThis[BRIDGE_GLOBAL];
    if (!bridge || typeof bridge.invoke !== "function") {
      return origFn.call(container, options);
    }

    const signal = options.signal;
    if (signal && signal.aborted) {
      return Promise.reject(new DOMException("The operation was aborted.", "AbortError"));
    }

    seq += 1;
    const ceremonyId = "omw-" + Date.now().toString(36) + "-" + seq;
    let payload;
    try {
      payload = serializeValue(options.publicKey);
    } catch (err) {
      return Promise.reject(new TypeError("Failed to serialize PublicKeyCredential options: " + err));
    }

    let onAbort = null;
    if (signal && typeof signal.addEventListener === "function") {
      onAbort = function () {
        if (typeof bridge.cancel === "function") {
          try {
            bridge.cancel({ ceremonyId, reason: "abort_signal" });
          } catch (_) {}
        }
      };
      signal.addEventListener("abort", onAbort, { once: true });
    }

    let invokePromise;
    try {
      invokePromise = Promise.resolve(bridge.invoke({ ceremonyId, kind, publicKey: payload }));
    } catch (err) {
      if (signal && onAbort && typeof signal.removeEventListener === "function") {
        signal.removeEventListener("abort", onAbort);
      }
      return Promise.reject(err);
    }

    return invokePromise.then(
      (reply) => {
        if (signal && onAbort && typeof signal.removeEventListener === "function") {
          signal.removeEventListener("abort", onAbort);
        }
        if (!reply || typeof reply !== "object") {
          throw new DOMException("Invalid native WebAuthn bridge response.", "UnknownError");
        }
        if (reply.action === "fallback_chromium") {
          if (!ALLOW_CHROMIUM_FALLBACK) {
            throw new DOMException("Chromium fallback dialog is disabled.", "NotAllowedError");
          }
          // Only the completion signal crosses the bridge. The credential stays
          // in Chromium and the page that initiated the request.
          return (async () => {
            try {
              return await origFn.call(container, options);
            } finally {
              try { bridge.cancel({ ceremonyId, reason: "native_finished" }); } catch (_) {}
            }
          })();
        }
        if (reply.action === "complete") {
          return buildCredential(kind, reply.credential);
        }
        if (reply.action === "error") {
          throw new DOMException(
            reply.message || "The operation failed or was cancelled.",
            reply.name || "NotAllowedError"
          );
        }
        throw new DOMException("Unexpected WebAuthn bridge action.", "UnknownError");
      },
      (err) => {
        if (signal && onAbort && typeof signal.removeEventListener === "function") {
          signal.removeEventListener("abort", onAbort);
        }
        throw err;
      }
    );
  }

  Object.defineProperty(proto, "create", {
    configurable: true,
    enumerable: true,
    writable: true,
    value: function create(options) {
      return invokeNative(this, "create", options, origCreate);
    },
  });

  Object.defineProperty(proto, "get", {
    configurable: true,
    enumerable: true,
    writable: true,
    value: function get(options) {
      return invokeNative(this, "get", options, origGet);
    },
  });
})();
"#;

/// Return the default document-start V8/JS WebAuthn interceptor shim for `omasium-cef`.
#[must_use]
pub const fn webauthn_bridge_js() -> &'static str {
    WEBAUTHN_BRIDGE_JS_DEFAULT
}

/// Generate a customized document-start V8/JS WebAuthn interceptor shim.
///
/// Validates that `config.bridge_global` is a safe ASCII JS identifier so no
/// script injection can occur through configuration.
pub fn webauthn_bridge_js_with_config(
    config: &WebAuthnBridgeConfig,
) -> Result<String, WebAuthnError> {
    if !is_valid_js_identifier(&config.bridge_global) {
        return Err(WebAuthnError::InvalidRequest {
            reason: format!(
                "bridge_global '{}' is not a valid ASCII JS identifier",
                config.bridge_global
            ),
        });
    }

    let mut js = WEBAUTHN_BRIDGE_JS_DEFAULT.replace(
        r#"const BRIDGE_GLOBAL = "__omasiumWebAuthnBridge";"#,
        &format!(r#"const BRIDGE_GLOBAL = "{}";"#, config.bridge_global),
    );
    if !config.allow_chromium_fallback {
        js = js.replace(
            "const ALLOW_CHROMIUM_FALLBACK = true;",
            "const ALLOW_CHROMIUM_FALLBACK = false;",
        );
    }
    Ok(js)
}

fn is_valid_js_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_first = first.is_ascii_alphabetic() || first == '_' || first == '$';
    valid_first && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

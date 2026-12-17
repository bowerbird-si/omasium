//! In-memory 0 ms `$redirect` surrogates and pre-parse scriptlet resources
//! registered with `adblock::Engine::use_resources`.

use adblock::resources::{MimeType, PermissionMask, Resource, ResourceType};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

/// Canonical 42-byte transparent 1×1 GIF89a (`R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7`).
pub const TRANSPARENT_1X1_GIF: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
    0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x01, 0x44, 0x00, 0x3b,
];

/// No-op JavaScript surrogate for `noopjs` / `noop.js`.
pub const NOOP_JS_BODY: &str = "(function(){\"use strict\";})();\n";

/// Compatibility-preserving no-op Google Tag Manager / `gtag` / `ga` surrogate (`noop-gtag`).
///
/// Invokes `event_callback` / `hitCallback` asynchronously so checkout buttons and SPA
/// navigations waiting on analytics callbacks never stall (`docs/shield.md` §2 & §6).
pub const NOOP_GTAG_BODY: &str = r#"(function(){
"use strict";
const noop = function(){};
const runCallback = function(cb){
  if (typeof cb === "function") {
    try { setTimeout(cb, 0); } catch (_) {}
  }
};
const dl = Array.isArray(window.dataLayer) ? window.dataLayer : (window.dataLayer = []);
if (typeof dl.push === "function" && !dl._omasiumWrapped) {
  const origPush = dl.push.bind(dl);
  dl.push = function(){
    for (let i = 0; i < arguments.length; i++) {
      const item = arguments[i];
      if (item && typeof item === "object") {
        runCallback(item.eventCallback);
        runCallback(item.event_callback);
      }
    }
    return origPush.apply(dl, arguments);
  };
  dl._omasiumWrapped = true;
}
if (typeof window.gtag !== "function") {
  window.gtag = function(){
    if (arguments.length >= 3 && arguments[2] && typeof arguments[2] === "object") {
      runCallback(arguments[2].event_callback);
    }
  };
}
if (typeof window.ga !== "function") {
  const ga = function(){
    for (let i = 0; i < arguments.length; i++) {
      const arg = arguments[i];
      if (typeof arg === "function") { runCallback(arg); }
      else if (arg && typeof arg === "object") { runCallback(arg.hitCallback); }
    }
  };
  ga.q = [];
  ga.l = Date.now();
  ga.create = noop;
  ga.getAll = function(){ return []; };
  ga.getByName = function(){ return null; };
  ga.remove = noop;
  window.ga = ga;
}
window.google_tag_manager = window.google_tag_manager || {};
})();
"#;

/// Empty HTML document surrogate (`noopframe` / `noop.html`).
pub const NOOP_HTML_BODY: &str = "<!DOCTYPE html><html><head></head><body></body></html>";

/// Empty JSON object surrogate (`noopjson`).
pub const NOOP_JSON_BODY: &str = "{}";

/// Pre-parse `set-constant` scriptlet function registered with `adblock-rust`.
pub const SCRIPTLET_SET_CONSTANT_JS: &str = r#"function setConstant(chain, rawValue) {
  if (!chain || typeof chain !== "string") { return; }
  const parseValue = (v) => {
    switch (v) {
      case "undefined": return undefined;
      case "false": return false;
      case "true": return true;
      case "null": return null;
      case "''": case "": return "";
      case "emptyObj": return {};
      case "emptyArr": return [];
      case "noopFunc": return function() {};
      case "trueFunc": return function() { return true; };
      case "falseFunc": return function() { return false; };
      case "NaN": return NaN;
      default: {
        if (/^-?\d+(\.\d+)?$/.test(v)) { return Number(v); }
        return v;
      }
    }
  };
  const constantValue = parseValue(String(rawValue ?? "undefined"));
  const parts = chain.split(".").filter(Boolean);
  if (parts.length === 0) { return; }
  const trapProperty = (owner, idx) => {
    const prop = parts[idx];
    if (idx === parts.length - 1) {
      try {
        Object.defineProperty(owner, prop, {
          configurable: true,
          get() { return constantValue; },
          set() {}
        });
      } catch (_) {}
      return;
    }
    let current = owner[prop];
    if (current && (typeof current === "object" || typeof current === "function")) {
      trapProperty(current, idx + 1);
      return;
    }
    try {
      Object.defineProperty(owner, prop, {
        configurable: true,
        get() { return current; },
        set(next) {
          current = next;
          if (current && (typeof current === "object" || typeof current === "function")) {
            trapProperty(current, idx + 1);
          }
        }
      });
    } catch (_) {}
  };
  trapProperty(window, 0);
}"#;

/// Pre-parse `abort-on-property-read` scriptlet function registered with `adblock-rust`.
pub const SCRIPTLET_ABORT_ON_PROPERTY_READ_JS: &str = r#"function abortOnPropertyRead(chain) {
  if (!chain || typeof chain !== "string") { return; }
  const magic = "__omasium_aopr_" + Math.random().toString(36).slice(2);
  const origOnError = window.onerror;
  window.onerror = function(msg) {
    if (typeof msg === "string" && msg.indexOf(magic) !== -1) { return true; }
    if (typeof origOnError === "function") { return origOnError.apply(this, arguments); }
    return false;
  };
  const abort = () => { throw new ReferenceError(magic); };
  const parts = chain.split(".").filter(Boolean);
  if (parts.length === 0) { return; }
  const trap = (owner, idx) => {
    const prop = parts[idx];
    if (idx === parts.length - 1) {
      try {
        Object.defineProperty(owner, prop, {
          configurable: true,
          get: abort,
          set() {}
        });
      } catch (_) {}
      return;
    }
    let current = owner[prop];
    if (current && (typeof current === "object" || typeof current === "function")) {
      trap(current, idx + 1);
      return;
    }
    try {
      Object.defineProperty(owner, prop, {
        configurable: true,
        get() { return current; },
        set(next) {
          current = next;
          if (current && (typeof current === "object" || typeof current === "function")) {
            trap(current, idx + 1);
          }
        }
      });
    } catch (_) {}
  };
  trap(window, 0);
}"#;

/// Pre-parse `abort-current-script` scriptlet function registered with `adblock-rust`.
pub const SCRIPTLET_ABORT_CURRENT_SCRIPT_JS: &str = r#"function abortCurrentScript(target, needle, context) {
  if (!target || typeof target !== "string") { return; }
  const magic = "__omasium_acs_" + Math.random().toString(36).slice(2);
  const origOnError = window.onerror;
  window.onerror = function(msg) {
    if (typeof msg === "string" && msg.indexOf(magic) !== -1) { return true; }
    if (typeof origOnError === "function") { return origOnError.apply(this, arguments); }
    return false;
  };
  const matches = (text, pattern) => {
    if (!pattern) { return true; }
    if (pattern.startsWith("/") && pattern.lastIndexOf("/") > 0) {
      const last = pattern.lastIndexOf("/");
      try { return new RegExp(pattern.slice(1, last), pattern.slice(last + 1)).test(text); }
      catch (_) { return false; }
    }
    return text.indexOf(pattern) !== -1;
  };
  const shouldAbort = () => {
    const cs = document.currentScript;
    if (!cs) { return false; }
    const content = (cs.textContent || "") + " " + (cs.src || "");
    if (!matches(content, needle)) { return false; }
    if (context && !matches(content, context)) { return false; }
    return true;
  };
  const parts = target.split(".").filter(Boolean);
  let owner = window;
  for (let i = 0; i < parts.length - 1; i++) {
    owner = owner && owner[parts[i]];
    if (!owner) { return; }
  }
  const prop = parts[parts.length - 1];
  const desc = Object.getOwnPropertyDescriptor(owner, prop);
  let value = owner[prop];
  try {
    Object.defineProperty(owner, prop, {
      configurable: true,
      get() {
        if (shouldAbort()) { throw new ReferenceError(magic); }
        return desc && desc.get ? desc.get.call(this) : value;
      },
      set(v) {
        if (desc && desc.set) { desc.set.call(this, v); }
        else { value = v; }
      }
    });
  } catch (_) {}
}"#;

/// Pre-parse `json-prune` scriptlet function registered with `adblock-rust`.
///
/// Wraps `JSON.parse` and `Response.prototype.json` before page scripts run so ad keys
/// such as `adPlacements`, `playerAds`, and `adSlots` are removed prior to parsing.
pub const SCRIPTLET_JSON_PRUNE_JS: &str = r#"function jsonPrune(rawPrunePaths, rawNeedlePaths) {
  if (!rawPrunePaths || typeof rawPrunePaths !== "string") { return; }
  const prunePaths = rawPrunePaths.split(/\s+/).filter(Boolean).map(p => p.split("."));
  const needlePaths = rawNeedlePaths ? String(rawNeedlePaths).split(/\s+/).filter(Boolean).map(p => p.split(".")) : [];
  const hasPath = (obj, path) => {
    let cur = obj;
    for (let i = 0; i < path.length; i++) {
      if (!cur || typeof cur !== "object" || !(path[i] in cur)) { return false; }
      cur = cur[path[i]];
    }
    return true;
  };
  const deletePath = (obj, path) => {
    if (!obj || typeof obj !== "object" || path.length === 0) { return; }
    let cur = obj;
    for (let i = 0; i < path.length - 1; i++) {
      const seg = path[i];
      if (seg === "[]" && Array.isArray(cur)) {
        const rest = path.slice(i + 1);
        for (const item of cur) { deletePath(item, rest); }
        return;
      }
      if (!cur || typeof cur !== "object" || !(seg in cur)) { return; }
      cur = cur[seg];
    }
    const leaf = path[path.length - 1];
    if (cur && typeof cur === "object" && leaf in cur) {
      delete cur[leaf];
    }
  };
  const pruneObject = (root) => {
    if (!root || typeof root !== "object") { return root; }
    for (const needle of needlePaths) {
      if (!hasPath(root, needle)) { return root; }
    }
    for (const path of prunePaths) {
      deletePath(root, path);
    }
    return root;
  };
  const origParse = JSON.parse;
  JSON.parse = function() {
    const parsed = origParse.apply(this, arguments);
    return pruneObject(parsed);
  };
  if (typeof Response !== "undefined" && Response.prototype && Response.prototype.json) {
    const origJson = Response.prototype.json;
    Response.prototype.json = function() {
      return origJson.apply(this, arguments).then(pruneObject);
    };
  }
}"#;

/// Decoded in-memory surrogate payload returned by Layer 2 `$redirect` rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurrogatePayload {
    pub name: String,
    pub mime: String,
    pub body: Vec<u8>,
}

/// Build the complete set of built-in `$redirect` surrogates and `+js(...)` scriptlet
/// [`Resource`] entries to install on every `adblock::Engine`.
pub fn builtin_resources() -> Vec<Resource> {
    vec![
        // --- Layer 2: In-memory 0 ms $redirect surrogates ---
        text_resource(
            "noopjs",
            &["noop.js", "noopjs.js", "abp-resource:blank-js", "empty"],
            MimeType::ApplicationJavascript,
            NOOP_JS_BODY,
        ),
        binary_resource(
            "1x1.gif",
            &["1x1-transparent.gif", "abp-resource:1x1-transparent-gif"],
            MimeType::ImageGif,
            TRANSPARENT_1X1_GIF,
        ),
        text_resource(
            "noop-gtag",
            &[
                "noop-gtag.js",
                "googletagmanager_gtm.js",
                "google-analytics_analytics.js",
                "google-analytics_ga.js",
                "gtag.js",
            ],
            MimeType::ApplicationJavascript,
            NOOP_GTAG_BODY,
        ),
        text_resource(
            "nooptext",
            &["noop.txt", "abp-resource:blank-text"],
            MimeType::TextPlain,
            "",
        ),
        text_resource(
            "noopcss",
            &["noop.css", "abp-resource:blank-css"],
            MimeType::TextCss,
            "",
        ),
        text_resource(
            "noopframe",
            &["noop.html", "abp-resource:blank-html"],
            MimeType::TextHtml,
            NOOP_HTML_BODY,
        ),
        text_resource(
            "noopjson",
            &["noop.json"],
            MimeType::ApplicationJson,
            NOOP_JSON_BODY,
        ),
        // --- Layer 4: Pre-parse +js(...) scriptlet resources ---
        scriptlet_resource(
            "set-constant.js",
            &["set.js", "set-constant"],
            SCRIPTLET_SET_CONSTANT_JS,
        ),
        scriptlet_resource(
            "abort-on-property-read.js",
            &["aopr.js", "abort-on-property-read"],
            SCRIPTLET_ABORT_ON_PROPERTY_READ_JS,
        ),
        scriptlet_resource(
            "abort-current-script.js",
            &["acs.js", "abort-current-script"],
            SCRIPTLET_ABORT_CURRENT_SCRIPT_JS,
        ),
        scriptlet_resource(
            "json-prune.js",
            &["jp.js", "json-prune"],
            SCRIPTLET_JSON_PRUNE_JS,
        ),
    ]
}

/// Look up one of the built-in `$redirect` surrogates directly by canonical name or alias.
pub fn lookup_builtin_surrogate(name: &str) -> Option<SurrogatePayload> {
    let key = name.trim().to_ascii_lowercase();
    match key.as_str() {
        "noopjs" | "noop.js" | "noopjs.js" | "abp-resource:blank-js" | "empty" => {
            Some(SurrogatePayload {
                name: "noopjs".to_owned(),
                mime: "application/javascript".to_owned(),
                body: NOOP_JS_BODY.as_bytes().to_vec(),
            })
        }
        "1x1.gif" | "1x1-transparent.gif" | "abp-resource:1x1-transparent-gif" => {
            Some(SurrogatePayload {
                name: "1x1.gif".to_owned(),
                mime: "image/gif".to_owned(),
                body: TRANSPARENT_1X1_GIF.to_vec(),
            })
        }
        "noop-gtag"
        | "noop-gtag.js"
        | "googletagmanager_gtm.js"
        | "google-analytics_analytics.js"
        | "google-analytics_ga.js"
        | "gtag.js" => Some(SurrogatePayload {
            name: "noop-gtag".to_owned(),
            mime: "application/javascript".to_owned(),
            body: NOOP_GTAG_BODY.as_bytes().to_vec(),
        }),
        "nooptext" | "noop.txt" | "abp-resource:blank-text" => Some(SurrogatePayload {
            name: "nooptext".to_owned(),
            mime: "text/plain".to_owned(),
            body: Vec::new(),
        }),
        "noopcss" | "noop.css" | "abp-resource:blank-css" => Some(SurrogatePayload {
            name: "noopcss".to_owned(),
            mime: "text/css".to_owned(),
            body: Vec::new(),
        }),
        "noopframe" | "noop.html" | "abp-resource:blank-html" => Some(SurrogatePayload {
            name: "noopframe".to_owned(),
            mime: "text/html".to_owned(),
            body: NOOP_HTML_BODY.as_bytes().to_vec(),
        }),
        "noopjson" | "noop.json" => Some(SurrogatePayload {
            name: "noopjson".to_owned(),
            mime: "application/json".to_owned(),
            body: NOOP_JSON_BODY.as_bytes().to_vec(),
        }),
        _ => None,
    }
}

/// Decode an `adblock-rust` `$redirect` `data:<mime>;base64,<payload>` URL into `(mime, body)`.
pub fn decode_redirect_data_url(data_url: &str) -> Option<(String, Vec<u8>)> {
    let rest = data_url.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    if let Some(mime) = meta.strip_suffix(";base64") {
        let body = BASE64_STANDARD.decode(payload).ok()?;
        let mime = if mime.is_empty() {
            "application/octet-stream"
        } else {
            mime
        };
        Some((mime.to_owned(), body))
    } else {
        let mime = if meta.is_empty() { "text/plain" } else { meta };
        Some((mime.to_owned(), payload.as_bytes().to_vec()))
    }
}

fn text_resource(name: &str, aliases: &[&str], mime: MimeType, body: &str) -> Resource {
    binary_resource(name, aliases, mime, body.as_bytes())
}

fn binary_resource(name: &str, aliases: &[&str], mime: MimeType, body: &[u8]) -> Resource {
    Resource {
        name: name.to_owned(),
        aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
        kind: ResourceType::Mime(mime),
        content: BASE64_STANDARD.encode(body),
        dependencies: Vec::new(),
        permission: PermissionMask::default(),
    }
}

fn scriptlet_resource(name: &str, aliases: &[&str], js_source: &str) -> Resource {
    Resource {
        name: name.to_owned(),
        aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
        kind: ResourceType::Template,
        content: BASE64_STANDARD.encode(js_source.as_bytes()),
        dependencies: Vec::new(),
        permission: PermissionMask::default(),
    }
}

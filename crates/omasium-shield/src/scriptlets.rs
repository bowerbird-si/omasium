//! Layer 4a: Pre-Parse Scriptlet Payload Generation (`BWB-1661`).
//!
//! Generates self-contained JS payloads executed inside
//! `CefRenderProcessHandler::OnContextCreated` BEFORE a page's first `<script>` runs.

use std::fmt::Write as _;

use adblock::Engine;

use crate::resources::{
    SCRIPTLET_ABORT_CURRENT_SCRIPT_JS, SCRIPTLET_ABORT_ON_PROPERTY_READ_JS,
    SCRIPTLET_JSON_PRUNE_JS, SCRIPTLET_SET_CONSTANT_JS,
};

/// Typed pre-parse scriptlet invocation (`docs/shield.md` §2 Layer 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptletCall {
    /// `set-constant(path, value)` — locks a global property chain to a constant value.
    SetConstant { path: String, value: String },
    /// `abort-on-property-read(path)` — aborts any script attempting to read `path`.
    AbortOnPropertyRead { path: String },
    /// `abort-current-script(target, needle?, context?)` — aborts inline/external scripts
    /// accessing `target` whose contents/src match `needle` (and optional `context`).
    AbortCurrentScript {
        target: String,
        needle: Option<String>,
        context: Option<String>,
    },
    /// `json-prune(prune_paths, needle_paths?)` — wraps `JSON.parse` & `Response.prototype.json`
    /// to strip matching JSON paths (e.g. `adPlacements`, `playerAds`, `adSlots`) before execution.
    JsonPrune {
        prune_paths: Vec<String>,
        needle_paths: Vec<String>,
    },
}

/// Generated JavaScript bundle ready for `CefRenderProcessHandler::OnContextCreated`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreParseScriptletBundle {
    pub js: String,
    pub has_scriptlets: bool,
}

impl PreParseScriptletBundle {
    pub const fn empty() -> Self {
        Self {
            js: String::new(),
            has_scriptlets: false,
        }
    }
}

/// Pull matched `+js(...)` pre-parse scriptlets for `url` from `adblock::Engine` and wrap
/// them in a strict IIFE suitable for `OnContextCreated`.
pub fn scriptlets_for_url(engine: &Engine, url: &str) -> PreParseScriptletBundle {
    let cosmetic = engine.url_cosmetic_resources(url);
    let trimmed = cosmetic.injected_script.trim();
    if trimmed.is_empty() {
        return PreParseScriptletBundle::empty();
    }
    let js = format!("(function(){{\n\"use strict\";\n{trimmed}\n}})();\n");
    PreParseScriptletBundle {
        js,
        has_scriptlets: true,
    }
}

/// Generate a standalone pre-parse JavaScript payload from explicit [`ScriptletCall`] entries.
///
/// Each scriptlet runtime helper is emitted at most once, all arguments are JSON-escaped to
/// prevent injection, and each invocation is guarded by `try { ... } catch (_) {}`.
pub fn build_pre_parse_payload(calls: &[ScriptletCall]) -> PreParseScriptletBundle {
    if calls.is_empty() {
        return PreParseScriptletBundle::empty();
    }

    let mut need_set_constant = false;
    let mut need_abort_read = false;
    let mut need_abort_script = false;
    let mut need_json_prune = false;

    for call in calls {
        match call {
            ScriptletCall::SetConstant { .. } => need_set_constant = true,
            ScriptletCall::AbortOnPropertyRead { .. } => need_abort_read = true,
            ScriptletCall::AbortCurrentScript { .. } => need_abort_script = true,
            ScriptletCall::JsonPrune { .. } => need_json_prune = true,
        }
    }

    let mut out = String::from("(function(){\n\"use strict\";\n");

    if need_set_constant {
        out.push_str(SCRIPTLET_SET_CONSTANT_JS);
        out.push('\n');
    }
    if need_abort_read {
        out.push_str(SCRIPTLET_ABORT_ON_PROPERTY_READ_JS);
        out.push('\n');
    }
    if need_abort_script {
        out.push_str(SCRIPTLET_ABORT_CURRENT_SCRIPT_JS);
        out.push('\n');
    }
    if need_json_prune {
        out.push_str(SCRIPTLET_JSON_PRUNE_JS);
        out.push('\n');
    }

    for call in calls {
        out.push_str("try {\n  ");
        match call {
            ScriptletCall::SetConstant { path, value } => {
                let p = escape_js_string(path);
                let v = escape_js_string(value);
                let _ = writeln!(out, "setConstant({p}, {v});");
            }
            ScriptletCall::AbortOnPropertyRead { path } => {
                let p = escape_js_string(path);
                let _ = writeln!(out, "abortOnPropertyRead({p});");
            }
            ScriptletCall::AbortCurrentScript {
                target,
                needle,
                context,
            } => {
                let t = escape_js_string(target);
                let n = escape_js_string(needle.as_deref().unwrap_or(""));
                let c = escape_js_string(context.as_deref().unwrap_or(""));
                let _ = writeln!(out, "abortCurrentScript({t}, {n}, {c});");
            }
            ScriptletCall::JsonPrune {
                prune_paths,
                needle_paths,
            } => {
                let prune_joined = prune_paths.join(" ");
                let needle_joined = needle_paths.join(" ");
                let p = escape_js_string(&prune_joined);
                let n = escape_js_string(&needle_joined);
                let _ = writeln!(out, "jsonPrune({p}, {n});");
            }
        }
        out.push_str("} catch (_) {}\n");
    }

    out.push_str("})();\n");

    PreParseScriptletBundle {
        js: out,
        has_scriptlets: true,
    }
}

fn escape_js_string(s: &str) -> String {
    serde_json::to_string(s)
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace("</", "<\\/")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

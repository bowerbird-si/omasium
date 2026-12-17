//! Layer 5: Zero-Flash Cosmetic Filtering, Procedural Rule Detection & 1-Click Element Zapper
//! (`BWB-1661`, `docs/shield.md` §2 Layer 5 & §3).

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use adblock::Engine;
use adblock::cosmetic_filter_cache::ProceduralOrActionFilter;
use serde::{Deserialize, Serialize};

use crate::types::{ShieldError, next_tmp_nonce, normalize_host};

/// Parsed procedural or action cosmetic rule returned for a specific URL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProceduralRule {
    /// Original JSON representation emitted by `adblock-rust`.
    pub raw_json: String,
    /// `(selector, style)` if the rule can be expressed as pure CSS (`:style(...)`).
    pub pure_css: Option<(String, String)>,
    /// `true` when the rule requires in-page procedural JS evaluation
    /// (`:has-text()`, `:upward()`, `:matches-css()`, `:remove()`, etc.).
    pub is_procedural: bool,
}

/// Initial cosmetic bundle injected at `document_start` to prevent ad/cookie-banner flashes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CosmeticBundle {
    /// Sorted domain-specific and complex CSS selectors to hide with `display: none !important`.
    pub hide_selectors: Vec<String>,
    /// Ready-to-inject CSS stylesheet covering `hide_selectors` and pure-CSS `:style()` actions.
    pub stylesheet: String,
    /// Parsed procedural/action cosmetic rules for this URL.
    pub procedural_rules: Vec<ProceduralRule>,
    /// `true` only when at least one non-CSS procedural rule exists for this host.
    ///
    /// Renderers MUST load the sandboxed procedural JS evaluator ONLY when this is `true`.
    pub has_procedural_rules: bool,
    /// Hostname-specific cosmetic exception selectors to pass into [`incremental_hidden_selectors`].
    pub exceptions: HashSet<String>,
    /// When `true` (`$generichide`), the renderer must NOT query incremental generic rules.
    pub generichide: bool,
    /// Pre-parse scriptlet JS matched for this URL.
    pub injected_script: String,
}

impl CosmeticBundle {
    pub fn empty() -> Self {
        Self::default()
    }
}

/// Incremental generic cosmetic CSS update produced on DOM mutations (`hidden_class_id_selectors`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IncrementalCosmeticUpdate {
    pub selectors: Vec<String>,
    pub stylesheet: String,
}

/// Procedural uBO/Brave selector operators requiring in-page JS evaluation.
const PROCEDURAL_OPERATORS: &[&str] = &[
    ":has-text(",
    ":upward(",
    ":matches-css(",
    ":matches-css-before(",
    ":matches-css-after(",
    ":matches-path(",
    ":xpath(",
    ":min-text-length(",
    ":watch-attr(",
    ":remove(",
    ":remove-attr(",
    ":remove-class(",
    ":style(",
    ":-abp-has(",
    ":-abp-contains(",
];

/// Detect whether a cosmetic filter selector contains uBO/Brave procedural operators.
pub fn detect_procedural_selector(selector: &str) -> bool {
    let lower = selector.to_ascii_lowercase();
    PROCEDURAL_OPERATORS.iter().any(|op| lower.contains(op))
}

/// Compute the initial `document_start` cosmetic hiding bundle for `url` from `adblock::Engine`.
pub fn cosmetic_resources_for_url(engine: &Engine, url: &str) -> CosmeticBundle {
    let resources = engine.url_cosmetic_resources(url);

    let mut hide_selectors: Vec<String> = resources.hide_selectors.into_iter().collect();
    hide_selectors.sort();

    let mut raw_procedural: Vec<String> = resources.procedural_actions.into_iter().collect();
    raw_procedural.sort();

    let mut procedural_rules = Vec::with_capacity(raw_procedural.len());
    let mut style_rules: Vec<(String, String)> = Vec::new();
    let mut has_procedural_rules = false;

    for raw_json in raw_procedural {
        let parsed = serde_json::from_str::<ProceduralOrActionFilter>(&raw_json).ok();
        let pure_css = parsed.as_ref().and_then(ProceduralOrActionFilter::as_css);
        let is_procedural = pure_css.is_none();
        if let Some((sel, style)) = &pure_css {
            style_rules.push((sel.clone(), style.clone()));
        }
        if is_procedural {
            has_procedural_rules = true;
        }
        procedural_rules.push(ProceduralRule {
            raw_json,
            pure_css,
            is_procedural,
        });
    }

    let mut stylesheet = build_hide_stylesheet(&hide_selectors);
    for (sel, style) in style_rules {
        let _ = writeln!(stylesheet, "{sel} {{ {style} }}");
    }

    CosmeticBundle {
        hide_selectors,
        stylesheet,
        procedural_rules,
        has_procedural_rules,
        exceptions: resources.exceptions,
        generichide: resources.generichide,
        injected_script: resources.injected_script,
    }
}

/// Incremental generic class/ID cosmetic lookup invoked on DOM mutations so Omasium never
/// injects a 40k-selector stylesheet into every tab (`docs/shield.md` §2 Layer 5).
pub fn incremental_hidden_selectors(
    engine: &Engine,
    classes: impl IntoIterator<Item = impl AsRef<str>>,
    ids: impl IntoIterator<Item = impl AsRef<str>>,
    exceptions: &HashSet<String>,
) -> IncrementalCosmeticUpdate {
    let mut selectors = engine.hidden_class_id_selectors(classes, ids, exceptions);
    selectors.sort();
    selectors.dedup();
    let stylesheet = build_hide_stylesheet(&selectors);
    IncrementalCosmeticUpdate {
        selectors,
        stylesheet,
    }
}

/// Format CSS hiding rules for a slice of selectors (`display: none !important`).
pub fn build_hide_stylesheet(selectors: &[String]) -> String {
    if selectors.is_empty() {
        return String::new();
    }
    let mut css = String::new();
    // Chunk into groups of 64 selectors so browser CSS parsers stay snappy.
    for chunk in selectors.chunks(64) {
        css.push_str(&chunk.join(", "));
        css.push_str(" { display: none !important; }\n");
    }
    css
}

/// Return a sandboxed procedural JS evaluator ONLY when `bundle.has_procedural_rules` is `true`.
///
/// Supports `:has-text()`, `:upward()`, `:matches-css()`, and `:remove()` rules serialized by
/// `adblock-rust` (`docs/shield.md` §2 Layer 5). Returns `None` on hosts with no procedural rules.
pub fn procedural_evaluator_script(bundle: &CosmeticBundle) -> Option<String> {
    if !bundle.has_procedural_rules {
        return None;
    }

    let procedural_json_items: Vec<&str> = bundle
        .procedural_rules
        .iter()
        .filter(|r| r.is_procedural)
        .map(|r| r.raw_json.as_str())
        .collect();

    if procedural_json_items.is_empty() {
        return None;
    }

    let rules_array = format!("[{}]", procedural_json_items.join(","));
    Some(format!(
        r#"(function(){{
"use strict";
const RULES = {rules_array};
const matchText = (el, arg) => {{
  const text = (el && el.textContent) || "";
  if (arg.startsWith("/") && arg.lastIndexOf("/") > 0) {{
    const last = arg.lastIndexOf("/");
    try {{ return new RegExp(arg.slice(1, last), arg.slice(last + 1)).test(text); }}
    catch (_) {{ return false; }}
  }}
  return text.indexOf(arg) !== -1;
}};
const matchCss = (el, arg) => {{
  const idx = arg.indexOf(":");
  if (idx <= 0) {{ return false; }}
  const prop = arg.slice(0, idx).trim();
  const expected = arg.slice(idx + 1).trim();
  const style = window.getComputedStyle(el);
  if (!style) {{ return false; }}
  const actual = (style.getPropertyValue(prop) || "").trim();
  return actual === expected;
}};
const evalRule = (rule) => {{
  if (!Array.isArray(rule.selector) || rule.selector.length === 0) {{ return; }}
  let nodes = [];
  const first = rule.selector[0];
  if (first && first.type === "css-selector") {{
    try {{ nodes = Array.from(document.querySelectorAll(first.arg)); }} catch (_) {{ return; }}
  }} else {{
    nodes = Array.from(document.querySelectorAll("*"));
  }}
  for (let i = (first && first.type === "css-selector" ? 1 : 0); i < rule.selector.length; i++) {{
    const op = rule.selector[i];
    if (!op) {{ continue; }}
    if (op.type === "has-text") {{
      nodes = nodes.filter(el => matchText(el, String(op.arg || "")));
    }} else if (op.type === "matches-css") {{
      nodes = nodes.filter(el => matchCss(el, String(op.arg || "")));
    }} else if (op.type === "upward") {{
      const next = [];
      const steps = Number(op.arg);
      for (const el of nodes) {{
        let cur = el;
        if (Number.isInteger(steps) && steps > 0) {{
          for (let s = 0; s < steps && cur; s++) {{ cur = cur.parentElement; }}
        }} else if (typeof op.arg === "string" && cur && cur.closest) {{
          cur = cur.closest(op.arg);
        }}
        if (cur && next.indexOf(cur) === -1) {{ next.push(cur); }}
      }}
      nodes = next;
    }}
  }}
  const action = rule.action;
  for (const el of nodes) {{
    if (!el) {{ continue; }}
    if (action && action.type === "remove") {{
      el.remove();
    }} else if (action && action.type === "style" && typeof action.arg === "string") {{
      el.setAttribute("style", (el.getAttribute("style") || "") + ";" + action.arg);
    }} else {{
      el.style.setProperty("display", "none", "important");
    }}
  }}
}};
const runAll = () => {{ for (const r of RULES) {{ try {{ evalRule(r); }} catch (_) {{}} }} }};
runAll();
if (typeof MutationObserver !== "undefined" && document.documentElement) {{
  new MutationObserver(runAll).observe(document.documentElement, {{ childList: true, subtree: true }});
}}
}})();
"#
    ))
}

// ---------------------------------------------------------------------------
// 1-Click Element Zapper (`custom-filters.txt` append + one-step undo)
// ---------------------------------------------------------------------------

/// Record of a single Element Zapper rule written to `custom-filters.txt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZapEntry {
    pub host: String,
    pub selector: String,
    pub filter_rule: String,
}

/// Format and validate an ABP/uBO cosmetic hiding rule for Element Zapper (`host##selector`).
pub fn format_zapper_rule(raw_host: &str, raw_selector: &str) -> Result<ZapEntry, ShieldError> {
    let host = normalize_host(raw_host);
    if host.is_empty()
        || host
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'#')
    {
        return Err(ShieldError::InvalidHost {
            host: raw_host.to_owned(),
            reason: "host must be non-empty without whitespace, control chars, or '#'".to_owned(),
        });
    }

    let selector = raw_selector.trim();
    if selector.is_empty()
        || selector
            .bytes()
            .any(|b| b == b'\n' || b == b'\r' || b == b'\0')
    {
        return Err(ShieldError::InvalidSelector {
            selector: raw_selector.to_owned(),
            reason: "selector must be non-empty single-line CSS".to_owned(),
        });
    }

    let filter_rule = format!("{host}##{selector}");
    Ok(ZapEntry {
        host,
        selector: selector.to_owned(),
        filter_rule,
    })
}

/// Format a per-site allowlist exception rule (`@@||blocked_host^$domain=on_site`).
pub fn format_allow_host_rule(blocked_host: &str, on_site: &str) -> Result<String, ShieldError> {
    let blocked = normalize_host(blocked_host);
    let site = normalize_host(on_site);
    if blocked.is_empty()
        || blocked
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(ShieldError::InvalidHost {
            host: blocked_host.to_owned(),
            reason: "blocked host is invalid".to_owned(),
        });
    }
    if site.is_empty()
        || site
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(ShieldError::InvalidHost {
            host: on_site.to_owned(),
            reason: "first-party site host is invalid".to_owned(),
        });
    }
    Ok(format!("@@||{blocked}^$domain={site}"))
}

/// Manages appending and undoing 1-click Element Zapper rules in `custom-filters.txt`.
#[derive(Debug, Default)]
pub struct ElementZapper {
    custom_filters_path: Option<PathBuf>,
    undo_stack: Vec<ZapEntry>,
}

impl ElementZapper {
    pub fn new(custom_filters_path: Option<PathBuf>) -> Self {
        Self {
            custom_filters_path,
            undo_stack: Vec::new(),
        }
    }

    pub fn custom_filters_path(&self) -> Option<&Path> {
        self.custom_filters_path.as_deref()
    }

    pub fn set_custom_filters_path(&mut self, path: Option<PathBuf>) {
        self.custom_filters_path = path;
    }

    pub fn undo_depth(&self) -> usize {
        self.undo_stack.len()
    }

    /// Append a cosmetic rule (`host##selector`) to `custom-filters.txt` and record it for undo.
    pub fn zap_selector(&mut self, host: &str, selector: &str) -> Result<ZapEntry, ShieldError> {
        let path = self
            .custom_filters_path
            .as_ref()
            .ok_or(ShieldError::CustomFiltersNotConfigured)?;
        let entry = format_zapper_rule(host, selector)?;

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let mut existing = if path.exists() {
            fs::read_to_string(path)?
        } else {
            String::from("! Omasium Shield custom filters (ABP/uBO syntax)\n")
        };

        if !existing.is_empty() && !existing.ends_with('\n') {
            existing.push('\n');
        }
        existing.push_str(&entry.filter_rule);
        existing.push('\n');

        atomic_write_text(path, &existing)?;
        self.undo_stack.push(entry.clone());
        Ok(entry)
    }

    /// Undo the most recent Element Zapper addition by removing its line from `custom-filters.txt`.
    pub fn undo_last_zap(&mut self) -> Result<Option<ZapEntry>, ShieldError> {
        let Some(last) = self.undo_stack.pop() else {
            return Ok(None);
        };
        let path = self
            .custom_filters_path
            .as_ref()
            .ok_or(ShieldError::CustomFiltersNotConfigured)?;

        if path.exists() {
            let content = fs::read_to_string(path)?;
            let mut lines: Vec<&str> = content.lines().collect();
            if let Some(idx) = lines
                .iter()
                .rposition(|line| line.trim() == last.filter_rule)
            {
                lines.remove(idx);
                let mut rebuilt = lines.join("\n");
                if !rebuilt.is_empty() {
                    rebuilt.push('\n');
                }
                atomic_write_text(path, &rebuilt)?;
            }
        }

        Ok(Some(last))
    }
}

fn atomic_write_text(path: &Path, content: &str) -> Result<(), ShieldError> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("custom-filters.txt");
    let tmp_name = format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        next_tmp_nonce()
    );
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, content)?;
    fs::rename(&tmp_path, path)?;
    Ok(())
}

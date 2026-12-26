//! Zero-dependency JavaScript helper for capturing a live, post-JS DOM snapshot
//! from Chromium/CEF via CDP `Runtime.evaluate` (`docs/reader.md` §2 Stage 1).

use serde::{Deserialize, Serialize};

/// Maximum UTF-8 byte size of the serialized HTML returned by [`live_dom_snapshot_js`].
pub const LIVE_DOM_SNAPSHOT_MAX_HTML_BYTES: usize = 4 * 1024 * 1024;

/// Typed representation of the JSON payload returned by [`live_dom_snapshot_js`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveDomSnapshot {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub canonical_url: Option<String>,
    #[serde(default)]
    pub site_name: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    pub html: String,
    #[serde(default)]
    pub selection_html: Option<String>,
}

const LIVE_DOM_SNAPSHOT_SCRIPT: &str = r#"(() => {
  const MAX_HTML_BYTES = 4 * 1024 * 1024;
  const MAX_SELECTION_BYTES = 1024 * 1024;

  function truncateUtf8(str, maxBytes) {
    if (!str) return "";
    if (str.length * 3 <= maxBytes) return str;
    if (typeof TextEncoder === "function") {
      const enc = new TextEncoder();
      if (enc.encode(str).length <= maxBytes) return str;
      let lo = 0;
      let hi = str.length;
      while (lo < hi) {
        const mid = (lo + hi + 1) >> 1;
        if (enc.encode(str.slice(0, mid)).length <= maxBytes) {
          lo = mid;
        } else {
          hi = mid - 1;
        }
      }
      if (lo > 0) {
        const code = str.charCodeAt(lo - 1);
        if (code >= 0xD800 && code <= 0xDBFF) lo -= 1;
      }
      return str.slice(0, lo);
    }
    return str.length <= maxBytes ? str : str.slice(0, maxBytes);
  }

  function queryMeta(doc, selectors) {
    if (!doc || typeof doc.querySelector !== "function") return null;
    for (let i = 0; i < selectors.length; i++) {
      try {
        const el = doc.querySelector(selectors[i]);
        if (!el) continue;
        const val = el.getAttribute("content") || el.getAttribute("datetime") || el.href || el.getAttribute("href") || "";
        const trimmed = String(val).trim();
        if (trimmed) return trimmed;
      } catch (_) {}
    }
    return null;
  }

  function isPreservedMathNode(el) {
    if (!el) return false;
    const tag = el.tagName ? String(el.tagName).toLowerCase() : "";
    if (tag === "math" || tag === "annotation" || tag === "semantics") return true;
    const cls = el.className && typeof el.className === "string" ? el.className : "";
    if (!cls) return false;
    return (
      cls.indexOf("katex-mathml") !== -1 ||
      cls.indexOf("mwe-math-mathml-a11y") !== -1 ||
      cls.indexOf("mwe-math-mathml-inline") !== -1 ||
      cls.indexOf("mwe-math-mathml-display") !== -1
    );
  }

  function isRemovableCloneTag(el) {
    const tag = el.tagName ? String(el.tagName).toLowerCase() : "";
    if (tag === "style") return true;
    if (tag === "script") {
      const ty = String(el.getAttribute("type") || "").trim().toLowerCase();
      if (ty === "application/ld+json" || ty.indexOf("math/tex") === 0) {
        return false;
      }
      return true;
    }
    return false;
  }

  function captureSelectionHtml(doc) {
    try {
      const win = typeof window !== "undefined" ? window : null;
      const sel = win && typeof win.getSelection === "function" ? win.getSelection() : null;
      if (!sel || !sel.rangeCount || sel.isCollapsed) return null;
      if (!String(sel).trim()) return null;
      const container = doc.createElement("div");
      for (let i = 0; i < sel.rangeCount; i++) {
        const range = sel.getRangeAt(i);
        if (range && typeof range.cloneContents === "function") {
          container.appendChild(range.cloneContents());
        }
      }
      const raw = String(container.innerHTML || "").trim();
      return raw ? truncateUtf8(raw, MAX_SELECTION_BYTES) : null;
    } catch (_) {
      return null;
    }
  }

  try {
    const doc = typeof document !== "undefined" ? document : null;
    const url = String(
      (typeof location !== "undefined" && location && location.href) ||
      (doc && doc.URL) ||
      ""
    );
    const title = String((doc && doc.title) || "");

    if (!doc || !doc.documentElement) {
      return JSON.stringify({
        url,
        title,
        canonical_url: null,
        site_name: null,
        author: null,
        published_at: null,
        html: "",
        selection_html: null,
      });
    }

    const canonical_url = queryMeta(doc, ['link[rel~="canonical"]']);
    const site_name = queryMeta(doc, [
      'meta[property="og:site_name"]',
      'meta[name="application-name"]',
    ]);
    const author = queryMeta(doc, [
      'meta[name="author"]',
      'meta[property="article:author"]',
      'meta[name="dc.creator"]',
      'meta[name="DC.creator"]',
    ]);
    const published_at = queryMeta(doc, [
      'meta[property="article:published_time"]',
      'meta[name="date"]',
      'meta[name="pubdate"]',
      'meta[name="DC.date.issued"]',
      'time[datetime]',
    ]);
    const selection_html = captureSelectionHtml(doc);

    const liveRoot = doc.documentElement;
    const cloneRoot = liveRoot.cloneNode(true);
    // Mark only the snapshot. Never copy current form values into this signal.
    const editing = doc.activeElement?.matches("textarea,input,select,[contenteditable=true]") ||
      Array.from(doc.querySelectorAll?.("textarea,input,select") ?? []).some(el => {
        if (el.type === "hidden" || !el.getClientRects().length) return false;
        if (el.type === "password") return true;
        if (el.tagName === "SELECT") {
          const options = Array.from(el.options);
          if (!el.multiple && !options.some(o => o.defaultSelected)) return el.selectedIndex > 0;
          return options.some(o => o.selected !== o.defaultSelected);
        }
        if (["radio", "checkbox"].includes(el.type)) return el.checked !== el.defaultChecked;
        return el.value !== el.defaultValue;
      });
    const wiki = /\.wikipedia\.org$/.test(doc.location?.hostname || "");
    const missingArticle = wiki && !doc.querySelector('#mw-content-text, .mw-parser-output');
    const gated = Array.from(doc.querySelectorAll?.(
      'dialog[open], [aria-modal="true"], [id="paywall" i], [class~="paywall" i], [data-testid*="paywall" i], [data-test-id*="paywall" i], iframe[src*="consent" i]'
    ) ?? []).some(el => el.getClientRects().length && el.checkVisibility?.({visibilityProperty:true, opacityProperty:true}) !== false);
    if (editing || gated || missingArticle || doc.querySelector('[role="application"], [contenteditable="true"][role="textbox"]') ||
        (doc.querySelector("video,audio") && !doc.querySelector("article,main p"))) {
      cloneRoot.setAttribute("data-omasium-skip-auto-reader", "1");
    }
    const getCS =
      typeof window !== "undefined" && typeof window.getComputedStyle === "function"
        ? window.getComputedStyle.bind(window)
        : null;

    const toRemove = [];
    const visitedDocs = [doc];
    const stack = [[liveRoot, cloneRoot, false, 0]];

    while (stack.length > 0) {
      const entry = stack.pop();
      const liveEl = entry[0];
      const cloneEl = entry[1];
      const inBody = entry[2];
      const frameDepth = entry[3] || 0;
      const tag = liveEl.tagName ? String(liveEl.tagName).toLowerCase() : "";

      if (isRemovableCloneTag(cloneEl)) {
        toRemove.push(cloneEl);
        continue;
      }

      const nextInBody = inBody || tag === "body";

      if (inBody && !isPreservedMathNode(liveEl)) {
        try {
          const liveWin =
            (liveEl.ownerDocument && liveEl.ownerDocument.defaultView) ||
            (typeof window !== "undefined" ? window : null);
          const cs =
            liveWin && typeof liveWin.getComputedStyle === "function"
              ? liveWin.getComputedStyle(liveEl)
              : getCS
                ? getCS(liveEl)
                : null;
          if (cs) {
            const disp = cs.display;
            const vis = cs.visibility;
            const op = cs.opacity;
            const isZeroOpacity =
              op === "0" ||
              op === 0 ||
              (typeof op === "string" && op.trim() !== "" && Number(op) === 0);
            if (disp === "none" || vis === "hidden" || vis === "collapse" || isZeroOpacity) {
              cloneEl.setAttribute("data-omasium-hidden", "1");
              if (disp === "none") {
                continue;
              }
            }
          }
        } catch (_) {}
      }

      try {
        if (
          typeof liveEl.hasAttribute === "function" &&
          liveEl.hasAttribute("href") &&
          typeof liveEl.href === "string" &&
          liveEl.href.length > 0
        ) {
          cloneEl.setAttribute("href", liveEl.href);
        }
        if (typeof liveEl.hasAttribute === "function" && liveEl.hasAttribute("src")) {
          const resolvedSrc =
            (typeof liveEl.currentSrc === "string" && liveEl.currentSrc.length > 0 && liveEl.currentSrc) ||
            (typeof liveEl.src === "string" && liveEl.src.length > 0 && liveEl.src) ||
            "";
          if (resolvedSrc) {
            cloneEl.setAttribute("src", resolvedSrc);
          }
        }
      } catch (_) {}

      if (
        nextInBody &&
        (tag === "iframe" || tag === "frame") &&
        frameDepth < 4 &&
        !(typeof cloneEl.hasAttribute === "function" && cloneEl.hasAttribute("data-omasium-hidden"))
      ) {
        try {
          const fdoc =
            liveEl.contentDocument ||
            (liveEl.contentWindow && liveEl.contentWindow.document) ||
            null;
          if (fdoc && fdoc.body && visitedDocs.indexOf(fdoc) === -1 && cloneEl.parentNode) {
            void fdoc.URL;
            const fKids = fdoc.body.children;
            if (fKids && fKids.length > 0) {
              visitedDocs.push(fdoc);
              const frameWrap = doc.createElement("section");
              frameWrap.setAttribute("data-omasium-same-origin-frame", "1");
              for (let i = 0; i < fKids.length; i++) {
                const fLive = fKids[i];
                const fClone =
                  typeof doc.importNode === "function"
                    ? doc.importNode(fLive, true)
                    : fLive.cloneNode(true);
                frameWrap.appendChild(fClone);
                stack.push([fLive, fClone, true, frameDepth + 1]);
              }
              cloneEl.parentNode.insertBefore(frameWrap, cloneEl);
              toRemove.push(cloneEl);
              continue;
            }
          }
        } catch (_) {}
      }

      const liveKids = liveEl.children;
      const cloneKids = cloneEl.children;
      if (liveEl.shadowRoot && liveEl.shadowRoot.children && liveEl.shadowRoot.children.length > 0) {
        try {
          const shadowWrap = doc.createElement("div");
          shadowWrap.setAttribute("data-omasium-shadow-root", "1");
          const srKids = liveEl.shadowRoot.children;
          for (let i = 0; i < srKids.length; i++) {
            const srLive = srKids[i];
            const srClone = srLive.cloneNode(true);
            shadowWrap.appendChild(srClone);
            stack.push([srLive, srClone, nextInBody, frameDepth]);
          }
          cloneEl.appendChild(shadowWrap);
        } catch (_) {}
      }
      if (liveKids && cloneKids) {
        const count = Math.min(liveKids.length, cloneKids.length);
        for (let i = count - 1; i >= 0; i--) {
          stack.push([liveKids[i], cloneKids[i], nextInBody, frameDepth]);
        }
      }
    }

    for (let i = 0; i < toRemove.length; i++) {
      const node = toRemove[i];
      if (node && node.parentNode) {
        node.parentNode.removeChild(node);
      }
    }

    const html = truncateUtf8(String(cloneRoot.outerHTML || ""), MAX_HTML_BYTES);

    return JSON.stringify({
      url,
      title,
      canonical_url,
      site_name,
      author,
      published_at,
      html,
      selection_html,
    });
  } catch (_) {
    return JSON.stringify({
      url: "",
      title: "",
      canonical_url: null,
      site_name: null,
      author: null,
      published_at: null,
      html: "",
      selection_html: null,
    });
  }
})()"#;

/// Returns a self-contained, zero-dependency JavaScript IIFE for `omasium-cef`
/// to evaluate via CDP `Runtime.evaluate`.
///
/// The script clones `document.documentElement` (never mutating the live page),
/// stamps `data-omasium-hidden="1"` on nodes hidden by computed CSS (`display: none`,
/// `visibility: hidden`, `opacity: 0`), resolves `src`/`href` attributes from live
/// DOM properties, captures any active `window.getSelection()` HTML, and returns a
/// serialized JSON [`LiveDomSnapshot`] payload bounded to `<= 4 MiB` of HTML.
#[must_use]
pub fn live_dom_snapshot_js() -> &'static str {
    LIVE_DOM_SNAPSHOT_SCRIPT
}

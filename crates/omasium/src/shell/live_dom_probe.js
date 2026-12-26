// One renderer-local identity per element. No attributes are written to the
// page. Weak keys survive reordering and cannot migrate to replacement nodes.
(function(options, controlState) {
  const key = Symbol.for('omasium.liveDom.v1');
  const state = document[key] ||= {
    ids: new WeakMap(), refs: new WeakMap(), next: 0, nextRef: 0,
    byId: new Map(), cleanup: new FinalizationRegistry(id => state.byId.delete(id))
  };
  function idOf(el) {
    if (!state.ids.has(el)) {
      const id = 'n' + performance.timeOrigin + '_' + (++state.next);
      state.ids.set(el, id);
      state.byId.set(id, new WeakRef(el));
      state.cleanup.register(el, id);
    }
    return state.ids.get(el);
  }
  const out = [];
  const inaccessibleFrames = [];
  let total = 0;
  let error;
  const snapshot = options.mode === 'snapshot';
  const refPrefix = typeof options.refPrefix === 'string' ? options.refPrefix : '';
  const rootFrameId = typeof options.frameId === 'string' && options.frameId ? options.frameId : 'main';
  const rootFrameUrl = location.href.slice(0, 8192);
  const MAX_FRAME_DEPTH = 6;
  const visitedDocs = [document];
  const compact = str => (str || '').replace(/\s+/g,' ').trim().slice(0,240);
  function inferRole(el) {
    const explicit = (el.getAttribute('role') || '').trim().toLowerCase();
    if (explicit) return explicit;
    const tag = el.tagName.toLowerCase();
    if (tag === 'a' && el.hasAttribute('href')) return 'link';
    if (tag === 'button') return 'button';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'select') return el.multiple || el.size > 1 ? 'listbox' : 'combobox';
    if (tag === 'input' && el.list) return 'combobox';
    if (tag === 'img') return 'img';
    if (tag === 'iframe' || tag === 'frame') return 'iframe';
    if (/^h[1-6]$/.test(tag)) return 'heading';
    if (tag === 'nav') return 'navigation';
    if (tag === 'main') return 'main';
    if (tag === 'article') return 'article';
    if (tag === 'form') return 'form';
    if (tag === 'input') {
      const t = (el.getAttribute('type') || 'text').toLowerCase();
      if (t === 'checkbox') return 'checkbox';
      if (t === 'radio') return 'radio';
      if (t === 'submit' || t === 'button' || t === 'reset') return 'button';
      if (t === 'search') return 'searchbox';
      return 'textbox';
    }
    return tag;
  }

  function inferName(el) {
    const aria = el.getAttribute('aria-label');
    if (aria && aria.trim()) return aria.trim();
    const labelledBy = el.getAttribute('aria-labelledby');
    if (labelledBy) {
      const root = el.getRootNode();
      const parts = labelledBy.split(/\s+/).map(id => {
        const target = root && typeof root.getElementById === 'function' ? root.getElementById(id) : null;
        return target ? (target.textContent || '').trim() : '';
      }).filter(Boolean);
      if (parts.length) return parts.join(' ');
    }
    if (el.labels && el.labels.length) {
      const label = Array.from(el.labels, item => item.innerText.trim()).filter(Boolean).join(" ");
      if (label) return label;
    }
    if (el.id) {
      try {
        const root = el.getRootNode();
        const lbl = root && typeof root.querySelector === 'function'
          ? root.querySelector('label[for="' + CSS.escape(el.id) + '"]')
          : null;
        if (lbl && (lbl.textContent || '').trim()) return lbl.textContent.trim();
      } catch (_) {}
    }
    const parentLabel = el.closest && el.closest('label');
    if (parentLabel && (parentLabel.textContent || '').trim()) {
      return parentLabel.textContent.trim();
    }
    const ph = el.getAttribute('placeholder');
    if (ph && ph.trim()) return ph.trim();
    const alt = el.getAttribute('alt');
    if (alt && alt.trim()) return alt.trim();
    const title = el.getAttribute('title');
    if (title && title.trim()) return title.trim();
    const tag = el.tagName.toLowerCase();
    if (tag === 'iframe' || tag === 'frame') {
      const fname = el.getAttribute('name');
      if (fname && fname.trim()) return fname.trim();
      return '';
    }
    if (el.matches('input[type="submit"],input[type="button"],input[type="reset"]')) return el.value;
    if (el.matches('input,textarea,select')) return '';
    const txt = (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim();
    if (txt) return txt.slice(0, 140);
    return '';
  }

  function isInteresting(el) {
    const tag = el.tagName.toLowerCase();
    if (['a','button','input','textarea','select','option','summary','h1','h2','h3','h4','h5','h6','nav','main','article','form','label','iframe','frame'].includes(tag)) return true;
    if (el.hasAttribute('role') || el.hasAttribute('data-testid') || el.hasAttribute('tabindex') || el.hasAttribute('onclick')) return true;
    return false;
  }

  function read(el, depth, offsetX, offsetY, frameId, frameUrl) {
    const role = inferRole(el);
    if (options.role && role !== options.role) return;
    if (options.ref && state.refs.get(el) !== options.ref) return;
    const globalWin = typeof window !== 'undefined' ? window : globalThis;
    const win = (el.ownerDocument && el.ownerDocument.defaultView) || globalWin;
    const cs = win.getComputedStyle(el);
    const r = el.getBoundingClientRect();
    const visibility = {
      display_none: cs.display === 'none',
      visibility_hidden: cs.visibility === 'hidden' || cs.visibility === 'collapse',
      opacity: Number(cs.opacity),
      aria_hidden: Boolean(el.closest('[aria-hidden="true"]'))
    };
    if (!visibility.display_none && !visibility.visibility_hidden && visibility.opacity > 0 &&
        typeof el.checkVisibility === 'function' &&
        !el.checkVisibility({opacityProperty:true,visibilityProperty:true})) {
      visibility.visibility_hidden = true;
    }
    if (snapshot) {
      if (!el.isConnected || visibility.display_none || visibility.visibility_hidden ||
          visibility.opacity <= 0 || visibility.aria_hidden || r.width <= 0 || r.height <= 0) return;
      if (!state.refs.has(el)) state.refs.set(el, '@' + refPrefix + 'e' + (++state.nextRef));
      const index = total++;
      if (index < options.offset || out.length >= options.limit) return;
    } else if (out.length >= 2048) {
      error = 'Too many candidates. Use a more specific locator.';
      return;
    }
    const control = el.matches('input,textarea,select');
    const ac = (el.getAttribute('autocomplete') || '').toLowerCase();
    const sensitiveHint = control
      ? [el.getAttribute('name') || '', el.id || '', el.getAttribute('aria-label') || '', el.getAttribute('placeholder') || '']
          .join(' ')
          .replace(/([a-z])([A-Z])/g, '$1 $2')
          .replace(/[_\-\.\/]+/g, ' ')
      : '';
    const sensitive = el.matches('input[type="password"],input[type="hidden"],input[type="file"],[autocomplete="one-time-code"],[data-sensitive],[data-secret]')
      || ac.includes('password')
      || ac.startsWith('cc-')
      || (control && /\b(pass(word|phrase)?|secret|token|api[_\-\s]?key|private[_\-\s]?key|totp|otp|cvv|cvc|pin|ssn|credit[_\-\s]?card)\b/i.test(sensitiveHint));
    const checked = el.matches('input[type="checkbox"],input[type="radio"]') ? el.checked
      : el.hasAttribute('aria-checked') ? el.getAttribute('aria-checked') === 'true' : null;
    const rootNode = el.getRootNode();
    const inShadow = Boolean(rootNode && rootNode.nodeType === 11 && 'host' in rootNode);
    out.push({
      node_id: idOf(el), ref_id: state.refs.get(el), role:role.slice(0,64), tag:el.localName,
      frame_id: frameId, frame_url: frameUrl,
      name: compact(inferName(el)).slice(0,140),
      text: control || el.localName === 'iframe' || el.localName === 'frame' ? '' : compact(el.innerText || el.textContent),
      value: !sensitive && typeof el.value === 'string' ? el.value.slice(0,256) : null,
      placeholder: compact(el.getAttribute('placeholder')) || null,
      test_id: compact(el.getAttribute('data-testid')) || null,
      in_shadow_dom: inShadow, depth: Math.min(depth,8),
      attached: Boolean(el.isConnected && (!el.ownerDocument || el.ownerDocument.defaultView !== null)),
      disabled:el.matches(':disabled') || Boolean(el.closest('[inert],[aria-disabled="true"]')),
      ...controlState(el, snapshot && !sensitive),
      checked,
      bbox: r.width > 0 && r.height > 0 ? {x:r.x + offsetX,y:r.y + offsetY,width:r.width,height:r.height} : null,
      visibility
    });
  }

  // Traverse light DOM, open shadow roots, and accessible same-origin iframes
  // in deterministic document order. Collect inaccessible cross-origin frames
  // so the CDP backend can probe them via isolated worlds / OOPIF sessions.
  function queryAllDeep(root, depth, scoped, offsetX, offsetY, frameId, frameUrl, frameDepth) {
    const matches = options.selector ? new Set(root.querySelectorAll(options.selector)) : null;
    const stack = Array.from(root.children || [], el => [el, depth, scoped]).reverse();
    while (stack.length && !error) {
      const [el, level, parentScoped] = stack.pop();
      if (el.matches('script,style,noscript,template')) continue;
      const selected = matches && matches.has(el);
      const inScope = parentScoped || selected;
      if (options.mode === 'css' ? selected : inScope && isInteresting(el)) {
        read(el, level, offsetX, offsetY, frameId, frameUrl);
      }
      if (el.shadowRoot) {
        queryAllDeep(el.shadowRoot, level + 1, inScope, offsetX, offsetY, frameId, frameUrl, frameDepth);
      }
      const tag = el.tagName ? el.tagName.toLowerCase() : '';
      if ((tag === 'iframe' || tag === 'frame') && frameDepth < MAX_FRAME_DEPTH) {
        const globalWin = typeof window !== 'undefined' ? window : globalThis;
        const fWin = (el.ownerDocument && el.ownerDocument.defaultView) || globalWin;
        const fcs = fWin.getComputedStyle(el);
        const fr = el.getBoundingClientRect();
        const frameVisible = fcs.display !== 'none'
          && fcs.visibility !== 'hidden'
          && fcs.visibility !== 'collapse'
          && Number(fcs.opacity) > 0
          && !el.closest('[aria-hidden="true"],[inert]')
          && fr.width > 0
          && fr.height > 0;
        if (frameVisible) {
          let childDoc = null;
          let accessDenied = false;
          try {
            childDoc = el.contentDocument || (el.contentWindow && el.contentWindow.document) || null;
            if (childDoc) { void childDoc.URL; }
          } catch (_) {
            accessDenied = true;
          }
          const childOffX = offsetX + fr.left + (parseFloat(fcs.borderLeftWidth) || 0) + (parseFloat(fcs.paddingLeft) || 0);
          const childOffY = offsetY + fr.top + (parseFloat(fcs.borderTopWidth) || 0) + (parseFloat(fcs.paddingTop) || 0);
          if (childDoc && childDoc.documentElement && visitedDocs.indexOf(childDoc) === -1) {
            visitedDocs.push(childDoc);
            const subId = 'same:' + (el.getAttribute('name') || el.id || ('f' + visitedDocs.length));
            const subUrl = String(childDoc.URL || el.src || '').slice(0, 8192);
            queryAllDeep(childDoc, level + 1, inScope, childOffX, childOffY, subId, subUrl, frameDepth + 1);
          } else if (accessDenied || (!childDoc && (el.src || el.getAttribute('src')))) {
            inaccessibleFrames.push({
              tag,
              name: compact(el.getAttribute('name') || el.id || ''),
              title: compact(el.getAttribute('title') || el.getAttribute('aria-label') || ''),
              src: String(el.src || el.getAttribute('src') || '').slice(0, 2048),
              offset_x: childOffX,
              offset_y: childOffY,
              width: fr.width,
              height: fr.height,
              depth: Math.min(level + 1, 8)
            });
          }
        }
      }
      for (let i=el.children.length-1;i>=0;i--) stack.push([el.children[i],level+1,inScope]);
    }
  }
  try {
    queryAllDeep(document, 0, !options.selector, 0, 0, rootFrameId, rootFrameUrl, 0);
  } catch (e) {
    if (e.name !== 'SyntaxError') throw e;
    error = 'Invalid CSS selector';
  }
  return JSON.stringify({url:rootFrameUrl, title:document.title.slice(0,512),
    nodes:error ? [] : out, total, inaccessible_frames: error ? [] : inaccessibleFrames, error});
})

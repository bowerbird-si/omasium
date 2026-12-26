// Inspect sanitized option labels and select an option by exact visible label
// across native <select> elements (light DOM & open Shadow DOM) and ARIA comboboxes.
(function(options) {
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
  const norm = s => (s || '').replace(/\s+/g, ' ').trim();
  const SENSITIVE_RE = /\b(pass(word|phrase)?|secret|token|api[_\-\s]?key|private[_\-\s]?key|totp|otp|cvv|cvc|pin|ssn|credit[_\-\s]?card)\b/i;

  function isSensitive(el) {
    if (!el) return false;
    if (el.hasAttribute?.('data-sensitive') || el.hasAttribute?.('data-secret')) return true;
    const hint = [
      el.getAttribute?.('name') || '',
      el.id || '',
      el.getAttribute?.('aria-label') || ''
    ].join(' ').replace(/([a-z])([A-Z])/g, '$1 $2').replace(/[_\-\.\/]+/g, ' ');
    return SENSITIVE_RE.test(hint);
  }

  function findInnerSelect(root) {
    if (!root) return null;
    if (root.tagName && root.tagName.toLowerCase() === 'select') return root;
    const stack = [];
    if (root.shadowRoot) stack.push(...Array.from(root.shadowRoot.children).reverse());
    stack.push(...Array.from(root.children || []).reverse());
    const found = [];
    while (stack.length && found.length < 2) {
      const el = stack.pop();
      if (el.tagName && el.tagName.toLowerCase() === 'select') {
        found.push(el);
        continue;
      }
      if (el.shadowRoot) {
        for (let i = el.shadowRoot.children.length - 1; i >= 0; i--) stack.push(el.shadowRoot.children[i]);
      }
      for (let i = el.children.length - 1; i >= 0; i--) stack.push(el.children[i]);
    }
    return found.length === 1 ? found[0] : null;
  }

  function listSelectOptions(selectEl) {
    const out = [];
    for (let i = 0; i < selectEl.options.length; i++) {
      const opt = selectEl.options[i];
      if (opt.hidden) continue;
      const label = norm(opt.label || opt.textContent).slice(0, 160);
      const groupDisabled = Boolean(opt.parentElement && opt.parentElement.tagName.toLowerCase() === 'optgroup' && opt.parentElement.disabled);
      out.push({
        index: i,
        label,
        selected: Boolean(opt.selected),
        disabled: Boolean(opt.disabled || groupDisabled)
      });
    }
    return out;
  }

  function viewportOffsetFor(node) {
    let x = 0, y = 0;
    try {
      const globalWin = typeof window !== 'undefined' ? window : globalThis;
      let win = node && node.ownerDocument && node.ownerDocument.defaultView;
      let guard = 0;
      while (win && win !== globalWin && win.frameElement && guard++ < 8) {
        const fe = win.frameElement;
        const pWin = (fe.ownerDocument && fe.ownerDocument.defaultView) || globalWin;
        const fr = fe.getBoundingClientRect();
        const cs = pWin.getComputedStyle(fe);
        x += fr.left + (parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.paddingLeft) || 0);
        y += fr.top + (parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.paddingTop) || 0);
        win = pWin;
      }
    } catch (_) {}
    return { x, y };
  }

  function queryVisibleAriaOptions(el) {
    const elDoc = el.ownerDocument || document;
    const root = el.getRootNode();
    const candidates = new Set();
    const addFrom = container => {
      if (!container || !container.querySelectorAll) return;
      for (const opt of container.querySelectorAll('[role="option"]')) candidates.add(opt);
    };
    const controlled = (el.getAttribute('aria-controls') || el.getAttribute('aria-owns') || '').trim();
    if (controlled) {
      for (const id of controlled.split(/\s+/).filter(Boolean)) {
        const list = (root && typeof root.getElementById === 'function' ? root.getElementById(id) : null)
          || (typeof elDoc.getElementById === 'function' ? elDoc.getElementById(id) : null);
        addFrom(list);
      }
    }
    addFrom(el);
    if (el.shadowRoot) addFrom(el.shadowRoot);
    if (!candidates.size) {
      const walk = r => {
        for (const lb of r.querySelectorAll('[role="listbox"]')) addFrom(lb);
        for (const child of r.querySelectorAll('*')) {
          if (child.shadowRoot) walk(child.shadowRoot);
        }
      };
      walk(elDoc);
    }
    return Array.from(candidates).filter(opt => {
      if (!opt.isConnected || opt.hidden || opt.closest('[aria-hidden="true"],[inert]')) return false;
      const globalWin = typeof window !== 'undefined' ? window : globalThis;
      const optWin = (opt.ownerDocument && opt.ownerDocument.defaultView) || globalWin;
      const cs = optWin.getComputedStyle(opt);
      if (cs.display === 'none' || cs.visibility === 'hidden' || Number(cs.opacity) <= 0) return false;
      const r = opt.getBoundingClientRect();
      return r.width > 0 && r.height > 0;
    });
  }

  const el = state.byId.get(options.nodeId)?.deref();
  if (!el || !el.isConnected) {
    return JSON.stringify({ ok: false, code: 'stale_target', error: 'Target element is detached' });
  }
  if (el.matches(':disabled') || el.closest('[inert],[aria-disabled="true"]')) {
    return JSON.stringify({ ok: false, code: 'control_disabled', error: 'Target select or combobox is disabled' });
  }

  const wanted = norm(options.label || '');
  const nativeSelect = findInnerSelect(el);

  if (nativeSelect) {
    if (nativeSelect.matches(':disabled') || nativeSelect.closest('[inert],[aria-disabled="true"]')) {
      return JSON.stringify({ ok: false, code: 'control_disabled', error: 'Target <select> is disabled' });
    }
    const opts = listSelectOptions(nativeSelect);
    const matches = opts.filter(o => o.label === wanted);
    if (!matches.length) {
      return JSON.stringify({
        ok: false,
        code: 'option_not_found',
        error: `No option matching exact label '${wanted}'`,
        available_options: opts.slice(0, 64).map(({ label, selected, disabled }) => ({ label, selected, disabled }))
      });
    }
    if (matches.length > 1) {
      return JSON.stringify({
        ok: false,
        code: 'ambiguous_option',
        error: `Multiple options match exact label '${wanted}'`,
        available_options: opts.slice(0, 64).map(({ label, selected, disabled }) => ({ label, selected, disabled }))
      });
    }
    const chosen = matches[0];
    if (chosen.disabled) {
      return JSON.stringify({
        ok: false,
        code: 'option_disabled',
        error: `Option '${wanted}' is disabled`,
        available_options: opts.slice(0, 64).map(({ label, selected, disabled }) => ({ label, selected, disabled }))
      });
    }
    try { nativeSelect.ownerDocument?.defaultView?.focus?.(); } catch (_) {}
    nativeSelect.focus();
    nativeSelect.selectedIndex = chosen.index;
    nativeSelect.options[chosen.index].selected = true;
    nativeSelect.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    nativeSelect.dispatchEvent(new Event('change', { bubbles: true, composed: true }));

    const afterOpts = listSelectOptions(nativeSelect);
    const selectedNow = afterOpts.filter(o => o.selected);
    const sensitive = isSensitive(nativeSelect) || isSensitive(el);
    const readbackOpt = nativeSelect.options[nativeSelect.selectedIndex];
    return JSON.stringify({
      ok: true,
      kind: 'native_select',
      node_id: idOf(nativeSelect),
      selected_label: readbackOpt ? norm(readbackOpt.label || readbackOpt.textContent) : null,
      selected_value: sensitive ? '[REDACTED]' : (readbackOpt ? String(readbackOpt.value || '').slice(0, 256) : null),
      selected_index: nativeSelect.selectedIndex,
      selected_labels: selectedNow.map(o => o.label),
      option_count: afterOpts.length,
      available_options: afterOpts.slice(0, 64).map(({ label, selected, disabled }) => ({ label, selected, disabled }))
    });
  }

  // Custom ARIA combobox / listbox path.
  const ariaOpts = queryVisibleAriaOptions(el);
  if (!ariaOpts.length) {
    return JSON.stringify({
      ok: false,
      code: 'listbox_closed',
      error: 'No visible listbox options found; expand combobox first',
      available_options: []
    });
  }
  const described = ariaOpts.map(opt => {
    const label = norm(opt.getAttribute('aria-label') || opt.innerText || opt.textContent).slice(0, 160);
    const disabled = Boolean(opt.matches(':disabled') || opt.getAttribute('aria-disabled') === 'true' || opt.closest('[inert],[aria-disabled="true"]'));
    const selected = opt.getAttribute('aria-selected') === 'true' || opt.getAttribute('aria-checked') === 'true';
    const r = opt.getBoundingClientRect();
    const off = viewportOffsetFor(opt);
    return { opt, label, disabled, selected, point: { x: off.x + r.x + r.width / 2, y: off.y + r.y + r.height / 2 } };
  });
  const matches = described.filter(o => o.label === wanted);
  if (!matches.length) {
    return JSON.stringify({
      ok: false,
      code: 'option_not_found',
      error: `No option matching exact label '${wanted}'`,
      available_options: described.slice(0, 64).map(({ label, selected, disabled }) => ({ label, selected, disabled }))
    });
  }
  if (matches.length > 1) {
    return JSON.stringify({
      ok: false,
      code: 'ambiguous_option',
      error: `Multiple options match exact label '${wanted}'`,
      available_options: described.slice(0, 64).map(({ label, selected, disabled }) => ({ label, selected, disabled }))
    });
  }
  if (matches[0].disabled) {
    return JSON.stringify({
      ok: false,
      code: 'option_disabled',
      error: `Option '${wanted}' is disabled`,
      available_options: described.slice(0, 64).map(({ label, selected, disabled }) => ({ label, selected, disabled }))
    });
  }
  return JSON.stringify({
    ok: true,
    kind: 'aria_listbox_click',
    option_node_id: idOf(matches[0].opt),
    point: matches[0].point,
    wanted_label: wanted,
    available_options: described.slice(0, 64).map(({ label, selected, disabled }) => ({ label, selected, disabled }))
  });
})

// Read-only scoped rendered text & structured control/dialog/table/dl extractor.
// Traverses light DOM, open Shadow DOM roots, and <slot> projections respecting
// computed visibility, while strictly masking sensitive fields before returning.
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
  function findByRef(wantedRef) {
    for (const weak of state.byId.values()) {
      const el = weak.deref();
      if (el && el.isConnected && state.refs.get(el) === wantedRef) return el;
    }
    return null;
  }

  const MAX_NODES = 2400;
  const MAX_OPTIONS = 64;
  const MAX_FRAME_DEPTH = 6;
  const visitedDocs = [document];
  const inaccessibleFrames = [];
  const SENSITIVE_RE = /\b(pass(word|phrase)?|secret|token|api[_\-\s]?key|private[_\-\s]?key|totp|otp|one[_\-\s]?time|cvv|cvc|pin|ssn|credit[_\-\s]?card|card[_\-\s]?number)\b/i;
  const norm = s => (s || '').replace(/\s+/g, ' ').trim();
  const clip = (s, n) => norm(s).slice(0, n);

  const redactedCategories = new Set();
  let redactedCount = 0;

  function labelForControl(el) {
    const aria = el.getAttribute?.('aria-label');
    if (aria && aria.trim()) return norm(aria);
    const labelledBy = el.getAttribute?.('aria-labelledby');
    if (labelledBy) {
      const root = el.getRootNode();
      const parts = labelledBy.split(/\s+/).map(id => {
        const t = root && root.getElementById ? root.getElementById(id) : null;
        return t ? norm(t.textContent) : '';
      }).filter(Boolean);
      if (parts.length) return parts.join(' ');
    }
    if (el.labels && el.labels.length) {
      const lbl = Array.from(el.labels, l => norm(l.innerText || l.textContent)).filter(Boolean).join(' ');
      if (lbl) return lbl;
    }
    if (el.id) {
      try {
        const root = el.getRootNode();
        const lbl = root && root.querySelector ? root.querySelector('label[for="' + CSS.escape(el.id) + '"]') : null;
        if (lbl) {
          const t = norm(lbl.textContent);
          if (t) return t;
        }
      } catch (_) {}
    }
    const parentLabel = el.closest && el.closest('label');
    if (parentLabel) {
      const t = norm(parentLabel.textContent);
      if (t) return t;
    }
    return norm(el.getAttribute?.('placeholder') || el.getAttribute?.('title') || el.getAttribute?.('name') || '');
  }

  function isSensitiveField(el) {
    if (!el || el.nodeType !== 1) return false;
    const tag = el.tagName.toLowerCase();
    if (el.hasAttribute('data-sensitive') || el.hasAttribute('data-secret')) return true;
    const ac = (el.getAttribute('autocomplete') || '').toLowerCase();
    if (ac === 'one-time-code' || ac.includes('password') || ac.startsWith('cc-')) return true;
    if (tag === 'input') {
      const t = (el.getAttribute('type') || 'text').toLowerCase();
      if (t === 'password' || t === 'hidden' || t === 'file') return true;
    }
    if (tag === 'input' || tag === 'textarea') {
      const hint = [
        el.getAttribute('name') || '',
        el.id || '',
        el.getAttribute('aria-label') || '',
        el.getAttribute('placeholder') || '',
        labelForControl(el)
      ].join(' ').replace(/([a-z])([A-Z])/g, '$1 $2').replace(/[_\-\.\/]+/g, ' ');
      if (SENSITIVE_RE.test(hint)) return true;
    }
    return false;
  }

  function isElementVisible(el) {
    if (!el || !el.isConnected) return false;
    const tag = el.tagName.toLowerCase();
    if (['script', 'style', 'noscript', 'template', 'head', 'svg'].includes(tag)) return false;
    if (el.hidden || el.getAttribute('aria-hidden') === 'true' || el.hasAttribute('inert')) return false;
    if (el.closest && el.closest('[aria-hidden="true"],[inert]')) return false;
    if (tag === 'slot') return true;
    const globalWin = typeof window !== 'undefined' ? window : globalThis;
    const win = (el.ownerDocument && el.ownerDocument.defaultView) || globalWin;
    const cs = win.getComputedStyle(el);
    if (!cs) return true;
    if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return false;
    if (Number(cs.opacity) <= 0) return false;
    if (cs.display === 'contents') return true;
    if (tag === 'dialog' && !el.open && el.getAttribute('open') === null) return false;
    if (typeof el.checkVisibility === 'function' && !el.checkVisibility({ opacityProperty: true, visibilityProperty: true })) {
      return false;
    }
    const r = el.getBoundingClientRect();
    if (r.width <= 0 && r.height <= 0 && !el.shadowRoot && el.children.length === 0) return false;
    return true;
  }

  function composedChildren(node) {
    if (node.nodeType !== 1) return [];
    const tag = node.tagName.toLowerCase();
    if (tag === 'slot' && typeof node.assignedNodes === 'function') {
      const assigned = node.assignedNodes({ flatten: true });
      return assigned.length ? assigned : Array.from(node.childNodes);
    }
    if (node.shadowRoot) {
      return Array.from(node.shadowRoot.childNodes);
    }
    return Array.from(node.childNodes);
  }

  function readComposedText(root, maxLen) {
    const parts = [];
    let len = 0;
    const limit = maxLen || 2000;
    function walk(n) {
      if (len >= limit) return;
      if (n.nodeType === 3) {
        const t = norm(n.textContent);
        if (t) {
          parts.push(t);
          len += t.length + 1;
        }
        return;
      }
      if (n.nodeType !== 1) return;
      if (!isElementVisible(n)) return;
      const tag = n.tagName.toLowerCase();
      if (tag === 'input' || tag === 'textarea' || tag === 'select') {
        if (isSensitiveField(n)) {
          parts.push('[REDACTED]');
          redactedCount += 1;
          redactedCategories.add('sensitive_input');
          len += 11;
          return;
        }
        if (tag === 'select') {
          const sel = Array.from(n.selectedOptions || [])
            .filter(o => !o.hidden)
            .map(o => norm(o.label || o.textContent))
            .filter(Boolean);
          if (sel.length) {
            parts.push(sel.join(', '));
            len += sel.join(', ').length + 1;
          }
          return;
        }
        if (typeof n.value === 'string' && n.value.trim()) {
          const v = clip(n.value, 200);
          parts.push(v);
          len += v.length + 1;
        }
        return;
      }
      for (const ch of composedChildren(n)) walk(ch);
    }
    walk(root);
    return parts.join(' ').replace(/\s+/g, ' ').trim().slice(0, limit);
  }

  function queryDeepAll(root, selector, acc, frameDepth) {
    const fd = frameDepth || 0;
    try {
      for (const el of root.querySelectorAll(selector)) acc.push(el);
    } catch (e) {
      if (e.name === 'SyntaxError') throw e;
    }
    const stack = Array.from(root.children || []).reverse();
    while (stack.length) {
      const el = stack.pop();
      if (el.shadowRoot) queryDeepAll(el.shadowRoot, selector, acc, fd);
      const tag = el.tagName ? el.tagName.toLowerCase() : '';
      if ((tag === 'iframe' || tag === 'frame') && fd < MAX_FRAME_DEPTH) {
        try {
          const childDoc = el.contentDocument || (el.contentWindow && el.contentWindow.document) || null;
          if (childDoc && childDoc.documentElement) {
            void childDoc.URL;
            queryDeepAll(childDoc, selector, acc, fd + 1);
          }
        } catch (_) {}
      }
      for (let i = el.children.length - 1; i >= 0; i--) stack.push(el.children[i]);
    }
  }

  function isDialogElement(el) {
    if (!el || el.nodeType !== 1) return false;
    const tag = el.tagName.toLowerCase();
    const role = (el.getAttribute('role') || '').trim().toLowerCase();
    return (tag === 'dialog' && (el.open || el.hasAttribute('open'))) ||
      role === 'dialog' || role === 'alertdialog' ||
      el.getAttribute('aria-modal') === 'true';
  }

  function readSelectOptions(selectEl) {
    const out = [];
    for (const opt of Array.from(selectEl.options || [])) {
      if (opt.hidden) continue;
      if (out.length >= MAX_OPTIONS) break;
      const lbl = clip(opt.label || opt.textContent, 160);
      if (!lbl) continue;
      const groupDisabled = Boolean(opt.parentElement && opt.parentElement.tagName.toLowerCase() === 'optgroup' && opt.parentElement.disabled);
      out.push({
        label: lbl,
        selected: Boolean(opt.selected),
        disabled: Boolean(opt.disabled || groupDisabled)
      });
    }
    return out;
  }

  function describeControl(el) {
    const tag = el.tagName.toLowerCase();
    const explicitRole = (el.getAttribute('role') || '').trim().toLowerCase();
    const role = explicitRole || (tag === 'select'
      ? (el.multiple || el.size > 1 ? 'listbox' : 'combobox')
      : tag === 'a' ? 'link'
      : tag === 'textarea' ? 'textbox'
      : tag === 'input' ? ((el.getAttribute('type') || 'text').toLowerCase())
      : tag);
    const sensitive = isSensitiveField(el);
    let value = null;
    if (sensitive) {
      value = '[REDACTED]';
      redactedCount += 1;
      redactedCategories.add('sensitive_input');
    } else if (tag === 'select') {
      const sel = Array.from(el.selectedOptions || [])
        .filter(o => !o.hidden)
        .map(o => clip(o.label || o.textContent, 160))
        .filter(Boolean);
      value = sel.join(', ') || null;
    } else if (tag === 'input' || tag === 'textarea') {
      const t = (el.getAttribute('type') || 'text').toLowerCase();
      if (t !== 'checkbox' && t !== 'radio' && typeof el.value === 'string') {
        value = el.value.slice(0, 256);
      }
    }
    const disabled = Boolean(el.matches(':disabled') || el.closest('[inert],[aria-disabled="true"]'));
    const checked = el.matches('input[type="checkbox"],input[type="radio"]')
      ? Boolean(el.checked)
      : el.hasAttribute('aria-checked') ? el.getAttribute('aria-checked') === 'true' : null;
    const pressed = el.hasAttribute('aria-pressed')
      ? el.getAttribute('aria-pressed') === 'true' : null;
    const readonly = Boolean(el.readOnly || el.getAttribute('aria-readonly') === 'true');
    const required = Boolean(el.required || el.getAttribute('aria-required') === 'true');
    const extra = typeof controlState === 'function' ? controlState(el, !sensitive) : {};
    const selected = typeof extra.selected === 'boolean'
      ? extra.selected
      : (el.hasAttribute('aria-selected') ? el.getAttribute('aria-selected') === 'true' : null);
    const name = clip(labelForControl(el) || (tag === 'button' || tag === 'a' || explicitRole ? readComposedText(el, 160) : ''), 160);
    const entry = {
      node_id: idOf(el),
      ref_id: state.refs.get(el) || null,
      tag,
      role,
      name,
      value,
      sensitive,
      disabled,
      selected,
      checked,
      expanded: typeof extra.expanded === 'boolean' ? extra.expanded : null,
      pressed,
      readonly,
      required,
      in_shadow_dom: Boolean(el.getRootNode() && el.getRootNode().nodeType === 11 && 'host' in el.getRootNode())
    };
    if (tag === 'select' && !sensitive) {
      const opts = readSelectOptions(el);
      entry.options = opts;
      entry.selected_label = (opts.find(o => o.selected) || {}).label || null;
    } else if (Array.isArray(extra.selected_items) && extra.selected_items.length) {
      entry.selected_items = extra.selected_items;
    }
    return entry;
  }

  function formatControlLine(c) {
    const flags = [];
    if (c.disabled) flags.push('disabled');
    if (c.selected === true) flags.push('selected');
    if (c.checked === true) flags.push('checked');
    if (c.checked === false) flags.push('unchecked');
    if (c.expanded === true) flags.push('expanded');
    if (c.expanded === false) flags.push('collapsed');
    if (c.pressed === true) flags.push('pressed');
    if (c.readonly) flags.push('readonly');
    if (c.required) flags.push('required');
    const head = c.ref_id ? `[${c.role} ${c.ref_id}]` : `[${c.role}]`;
    const flagStr = flags.length ? ` (${flags.join(', ')})` : '';
    const valStr = c.value !== null && c.value !== '' ? ` = ${c.value}` : '';
    let line = `${head} ${c.name || '(unnamed)'}${valStr}${flagStr}`;
    if (Array.isArray(c.options) && c.options.length) {
      const optSummary = c.options.slice(0, 20).map(o =>
        (o.selected ? '*' : '') + o.label + (o.disabled ? ' [disabled]' : '')
      ).join(' | ');
      line += ` [options: ${optSummary}${c.options.length > 20 ? ' | …' : ''}]`;
    }
    return line;
  }

  function extractDl(dlEl) {
    const pairs = [];
    let currentTerms = [];
    function collect(node) {
      for (const ch of composedChildren(node)) {
        if (ch.nodeType !== 1 || !isElementVisible(ch)) continue;
        const tag = ch.tagName.toLowerCase();
        if (tag === 'dt') {
          const t = readComposedText(ch, 240);
          if (t) currentTerms.push(t);
        } else if (tag === 'dd') {
          const v = readComposedText(ch, 500);
          const term = currentTerms.length ? currentTerms.join(' / ') : '';
          if (term || v) pairs.push({ term, value: v });
          currentTerms = [];
        } else if (tag === 'div' || tag === 'section' || tag === 'slot') {
          collect(ch);
        }
      }
    }
    collect(dlEl);
    if (currentTerms.length) {
      pairs.push({ term: currentTerms.join(' / '), value: '' });
    }
    return pairs;
  }

  function extractTable(tableEl) {
    const headers = [];
    const rows = [];
    function collectRows(node) {
      for (const ch of composedChildren(node)) {
        if (ch.nodeType !== 1 || !isElementVisible(ch)) continue;
        const tag = ch.tagName.toLowerCase();
        const role = (ch.getAttribute('role') || '').trim().toLowerCase();
        if (tag === 'tr' || role === 'row') {
          const rowCells = [];
          const rowHeaders = [];
          for (const cell of composedChildren(ch)) {
            if (cell.nodeType !== 1 || !isElementVisible(cell)) continue;
            const ct = cell.tagName.toLowerCase();
            const cr = (cell.getAttribute('role') || '').trim().toLowerCase();
            if (ct === 'th' || cr === 'columnheader' || cr === 'rowheader') {
              rowHeaders.push(readComposedText(cell, 240));
            } else if (ct === 'td' || cr === 'cell' || cr === 'gridcell') {
              rowCells.push(readComposedText(cell, 400));
            }
          }
          if (rowHeaders.length && !rowCells.length && !headers.length) {
            headers.push(...rowHeaders);
          } else if (rowHeaders.length && rowCells.length) {
            rows.push([...rowHeaders, ...rowCells]);
          } else if (rowCells.length) {
            rows.push(rowCells);
          }
        } else if (['thead', 'tbody', 'tfoot', 'slot', 'div'].includes(tag) || role === 'rowgroup') {
          collectRows(ch);
        }
      }
    }
    collectRows(tableEl);
    return { headers, rows };
  }

  let roots = [];
  let error = null;
  try {
    if (options.ref) {
      const el = findByRef(options.ref);
      if (!el) {
        error = 'Snapshot ref not found in current document';
      } else {
        roots = [el];
      }
    } else if (options.selector) {
      queryDeepAll(document, options.selector, roots);
      roots = roots.filter(isElementVisible);
    } else if (options.scope === 'dialog') {
      const all = [];
      queryDeepAll(document, 'dialog[open],[role="dialog"],[role="alertdialog"],[aria-modal="true"]', all);
      roots = all.filter(isElementVisible);
    } else if (options.scope === 'main') {
      const all = [];
      queryDeepAll(document, 'main,[role="main"]', all);
      roots = all.filter(isElementVisible);
      if (!roots.length && document.body) roots = [document.body];
    } else if (document.body) {
      roots = [document.body];
    } else if (document.documentElement) {
      roots = [document.documentElement];
    }
  } catch (e) {
    if (e.name !== 'SyntaxError') throw e;
    error = 'Invalid CSS selector';
  }

  // Deduplicate nested roots so we don't emit duplicate subtrees.
  roots = roots.filter((el, idx) => !roots.some((other, j) => j !== idx && other.contains && other.contains(el)));

  const lines = [];
  const dialogs = [];
  const definitionLists = [];
  const tables = [];
  const controls = [];
  const visited = new WeakSet();
  let nodeCount = 0;
  let truncatedByNodes = false;

  const CONTROL_TAGS = new Set(['button', 'input', 'textarea', 'select']);
  const CONTROL_ROLES = new Set(['button', 'checkbox', 'radio', 'switch', 'tab', 'combobox', 'listbox', 'option', 'textbox', 'searchbox', 'spinbutton', 'slider']);

  function isControlEl(el) {
    const tag = el.tagName.toLowerCase();
    const role = (el.getAttribute('role') || '').trim().toLowerCase();
    return CONTROL_TAGS.has(tag) || CONTROL_ROLES.has(role);
  }

  function hasDirectText(el) {
    for (const ch of composedChildren(el)) {
      if (ch.nodeType === 3 && norm(ch.textContent)) return true;
    }
    return false;
  }

  function walkNode(node, inDialog, frameDepth) {
    const fd = frameDepth || 0;
    if (nodeCount >= MAX_NODES) {
      truncatedByNodes = true;
      return;
    }
    if (node.nodeType === 3) {
      const t = norm(node.textContent);
      if (t) lines.push(t);
      return;
    }
    if (node.nodeType !== 1 || visited.has(node)) return;
    if (!isElementVisible(node)) return;
    visited.add(node);
    nodeCount += 1;

    const tag = node.tagName.toLowerCase();
    const role = (node.getAttribute('role') || '').trim().toLowerCase();

    if (tag === 'iframe' || tag === 'frame') {
      if (fd >= MAX_FRAME_DEPTH) return;
      let childDoc = null;
      let accessDenied = false;
      try {
        childDoc = node.contentDocument || (node.contentWindow && node.contentWindow.document) || null;
        if (childDoc) { void childDoc.URL; }
      } catch (_) {
        accessDenied = true;
      }
      if (childDoc && (childDoc.body || childDoc.documentElement) && visitedDocs.indexOf(childDoc) === -1) {
        visitedDocs.push(childDoc);
        const frameLabel = clip(
          node.getAttribute('title') || node.getAttribute('aria-label') || childDoc.title || node.getAttribute('name') || '',
          140
        ) || 'Embedded Frame';
        const markerIdx = lines.length;
        lines.push(`[frame: ${frameLabel}]`);
        walkNode(childDoc.body || childDoc.documentElement, inDialog, fd + 1);
        if (lines.length > markerIdx + 1) {
          lines.push('[/frame]');
        } else {
          lines.pop();
        }
      } else if (accessDenied || (!childDoc && (node.src || node.getAttribute('src')))) {
        inaccessibleFrames.push({
          tag,
          name: clip(node.getAttribute('name') || node.id || '', 120),
          title: clip(node.getAttribute('title') || node.getAttribute('aria-label') || '', 140),
          src: String(node.src || node.getAttribute('src') || '').slice(0, 2048)
        });
      }
      return;
    }

    if (!inDialog && isDialogElement(node)) {
      const title = clip(labelForControl(node) || (() => {
        const h = [];
        queryDeepAll(node, 'h1,h2,h3,h4,[role="heading"]', h, fd);
        const first = h.find(isElementVisible);
        return first ? readComposedText(first, 140) : '';
      })(), 140) || 'Dialog';
      const startIdx = lines.length;
      lines.push(`[dialog: ${title}]`);
      for (const ch of composedChildren(node)) walkNode(ch, true, fd);
      const dialogText = lines.slice(startIdx + 1).join('\n').trim();
      dialogs.push({ title, text: dialogText.slice(0, 4000) });
      lines.push('[/dialog]');
      return;
    }

    if (/^h[1-6]$/.test(tag) || role === 'heading') {
      const lvl = /^h([1-6])$/.test(tag) ? Number(tag[1]) : (Number(node.getAttribute('aria-level')) || 2);
      const txt = readComposedText(node, 300);
      if (txt) lines.push('#'.repeat(Math.min(Math.max(lvl, 1), 6)) + ' ' + txt);
      return;
    }

    if (tag === 'dl') {
      const pairs = extractDl(node);
      if (pairs.length) {
        definitionLists.push(pairs);
        for (const p of pairs) {
          lines.push(p.term ? `${p.term}: ${p.value}` : p.value);
        }
      }
      return;
    }

    if (tag === 'table' || role === 'table' || role === 'grid') {
      const tbl = extractTable(node);
      if (tbl.headers.length || tbl.rows.length) {
        tables.push(tbl);
        if (tbl.headers.length) lines.push('| ' + tbl.headers.join(' | ') + ' |');
        for (const r of tbl.rows) lines.push('| ' + r.join(' | ') + ' |');
      }
      return;
    }

    if (isControlEl(node)) {
      const ctrl = describeControl(node);
      controls.push(ctrl);
      lines.push(formatControlLine(ctrl));
      // Still descend into non-native composite containers (e.g. shadow combobox hosting a <select> or options)
      if (!CONTROL_TAGS.has(tag)) {
        for (const ch of composedChildren(node)) {
          if (ch.nodeType === 1) walkNode(ch, inDialog, fd);
        }
      }
      return;
    }

    if (tag === 'p' || tag === 'li' || tag === 'figcaption' || role === 'status' || role === 'alert') {
      const kids = composedChildren(node);
      const hasComplexChild = kids.some(k => k.nodeType === 1 && (
        isControlEl(k) || isDialogElement(k) || ['dl', 'table', 'ul', 'ol', 'iframe', 'frame'].includes(k.tagName.toLowerCase())
      ));
      if (!hasComplexChild) {
        const txt = readComposedText(node, 1000);
        if (txt) {
          const prefix = tag === 'li' ? '- ' : (role === 'alert' || role === 'status') ? `[${role}] ` : '';
          lines.push(prefix + txt);
        }
        return;
      }
    }

    const children = composedChildren(node);
    const hasElementChild = children.some(c => c.nodeType === 1);
    if (!hasElementChild) {
      const txt = readComposedText(node, 1000);
      if (txt) lines.push(txt);
      return;
    }

    if (hasDirectText(node)) {
      for (const ch of children) walkNode(ch, inDialog, fd);
    } else {
      for (const ch of children) {
        if (ch.nodeType === 1) walkNode(ch, inDialog, fd);
      }
    }
  }

  if (!error) {
    for (const r of roots) walkNode(r, false, 0);
  }

  const fullText = lines.filter(Boolean).join('\n');
  return JSON.stringify({
    url: location.href.slice(0, 8192),
    title: (document.title || '').slice(0, 512),
    scope: options.scope || (options.ref ? 'ref' : options.selector ? 'selector' : 'document'),
    root_count: roots.length,
    text: error ? '' : fullText,
    dialogs: error ? [] : dialogs,
    definition_lists: error ? [] : definitionLists,
    tables: error ? [] : tables,
    controls: error ? [] : controls,
    inaccessible_frames: error ? [] : inaccessibleFrames,
    redacted_count: redactedCount,
    redacted_categories: Array.from(redactedCategories),
    truncated_by_nodes: truncatedByNodes,
    error
  });
})

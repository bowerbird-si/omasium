// Read only explicit widget relationships and visible chip labels. Never
// derive selections from the draft value or from hidden form fields.
(function controlState(el, includeItems) {
  function flag(node, name) {
    const value = node.getAttribute(name);
    if (value === 'true' || value === 'false') return value === 'true';
  }
  const state = {
    expanded: flag(el, 'aria-expanded'),
    selected: el.matches('option') ? el.selected : flag(el, 'aria-selected'),
    multiselectable: flag(el, 'aria-multiselectable'),
  };
  if (!includeItems) return state;
  const combo = el.closest('[role="combobox"],select,input[list]');
  if (!combo) return state;
  const editor = [...combo.querySelectorAll('input:not([type="hidden"]),textarea')].find(visible) || combo;
  if (el !== combo && el !== editor) return state;
  const attr = name => editor.getAttribute(name) || combo.getAttribute(name) || '';
  const root = combo.getRootNode();
  const linked = ids => ids.trim().split(/\s+/).filter(Boolean).map(id => root && typeof root.getElementById === 'function' ? root.getElementById(id) : null).filter(Boolean);
  const controlled = attr('aria-controls') || attr('aria-owns') || attr('list');
  const lists = linked(controlled);
  if (controlled) state.controls = controlled.slice(0,256);
  const active = attr('aria-activedescendant');
  if (active) state.active_descendant = active.slice(0,256);
  state.expanded ??= flag(editor, 'aria-expanded') ?? flag(combo, 'aria-expanded');
  state.multiselectable ??= flag(combo, 'aria-multiselectable');
  if (lists.some(list => flag(list, 'aria-multiselectable')) || combo.multiple) state.multiselectable = true;

  const items = new Set();
  function add(text) {
    const label = (text || '').replace(/\s+/g,' ').trim();
    if (label) items.add(label);
  }
  function visible(node) {
    return !node.closest('[aria-hidden="true"]') &&
      node.checkVisibility({opacityProperty:true,visibilityProperty:true}) && node.getClientRects().length;
  }
  if (combo.matches('select')) {
    for (const opt of combo.selectedOptions) {
      if (!opt.hidden) add(opt.label || opt.textContent);
    }
    const visibleOptions = [];
    let truncated = false;
    for (const opt of Array.from(combo.options || [])) {
      if (opt.hidden) continue;
      const lbl = (opt.label || opt.textContent || '').replace(/\s+/g, ' ').trim();
      if (!lbl) continue;
      if (visibleOptions.length >= 32) {
        truncated = true;
        break;
      }
      if (lbl.length > 120) truncated = true;
      visibleOptions.push(lbl.slice(0, 120));
    }
    if (visibleOptions.length) {
      state.options = visibleOptions;
      if (truncated) state.options_truncated = true;
    }
  }
  const groups = new Set([...lists, ...linked(attr('aria-describedby')), combo]);
  // Limit unlinked chip discovery to a local container with a single editor.
  for (let p = combo.parentElement, i = 0; p && i < 3; p = p.parentElement, i++) {
    if (p.matches('body,form,main,section,dialog') || p.querySelectorAll('[role="combobox"],select,input[list]').length !== 1) break;
    groups.add(p);
    if (p.matches('[role="group"],fieldset')) break;
  }
  const chips = '[aria-roledescription="chip"],[data-chip]';
  const options = '[role="option"][aria-selected="true"],[role="option"][aria-checked="true"]';
  const removals = 'button[aria-label],[role="button"][aria-label]';
  const inspected = new Set();
  for (const group of groups) {
    for (const item of group.querySelectorAll([chips,options,removals].join(','))) {
      if (inspected.has(item) || !visible(item) || item.matches('[aria-selected="false"]')) continue;
      inspected.add(item);
      if (item.matches(chips)) {
        const label = item.getAttribute('aria-label') || Array.from(item.childNodes, part =>
          part.nodeType === Node.TEXT_NODE ? part.textContent :
            (part.matches?.('button,[role="button"]') ? '' : part.innerText)).join(' ');
        add(label);
        state.multiselectable = true;
      } else if (item.matches(options)) {
        add(item.getAttribute('aria-label') || item.innerText);
      } else if (!item.closest(chips)) {
        const remove = /^remove\s+(.+)$/i.exec(item.getAttribute('aria-label') || '');
        if (!remove || !item.parentElement?.innerText?.includes(remove[1])) continue;
        add(remove[1]);
        state.multiselectable = true;
      }
    }
  }
  if (items.size > 1) state.multiselectable = true;
  if (state.multiselectable || items.size) {
    state.selected_count = items.size;
    const labels = Array.from(items).slice(0,16);
    state.selected_items = labels.map(label => label.slice(0,120));
    state.selected_items_truncated = labels.length !== items.size || labels.some(label => label.length > 120);
  }
  return state;
})

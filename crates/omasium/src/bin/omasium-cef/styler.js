(() => {
  if (!/^https?:$/.test(location.protocol) || document.contentType !== 'text/html') return;
  const key = Symbol.for('omasium.pageStyle');
  const css = __CSS__;
  try {
    const old = document[key];
    if (!css) {
      if (old) {
        document.adoptedStyleSheets = document.adoptedStyleSheets.filter(sheet => sheet !== old);
        delete document[key];
      }
      return;
    }
    const sheet = old || new CSSStyleSheet();
    sheet.replaceSync(css);
    if (!document.adoptedStyleSheets.includes(sheet)) {
      document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
    }
    document[key] = sheet;
  } catch {
    // Unsupported documents keep their own styles.
  }
})();

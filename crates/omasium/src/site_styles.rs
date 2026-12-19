//! Local user styles. A rule is for one exact top-level origin across ordinary profiles.
use std::collections::BTreeMap;
use std::path::Path;
use url::Url;

pub type Styles = BTreeMap<String, String>;

fn origin(input: &str) -> Option<String> {
    let url = Url::parse(input).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.origin().ascii_serialization())
}

pub fn load(config_dir: &Path) -> Result<Styles, String> {
    let path = config_dir.join("styles.json");
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Styles::new()),
        Err(e) => return Err(e.to_string()),
    };
    use std::io::Read;
    let mut bytes = vec![];
    file.take(262145)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 262144 {
        return Err("styles.json exceeds 256 KiB".into());
    }
    let rules: Styles = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    for (key, css) in &rules {
        if origin(key).as_ref() != Some(key) {
            return Err("Use an exact HTTP(S) origin without a trailing slash or path".into());
        }
        if css.len() > 65536 || css.contains('\0') {
            return Err("Invalid or oversized CSS (64 KiB per site)".into());
        }
    }
    Ok(rules)
}

/// Send only the selected site's CSS into the page. Replacing the constructed sheet
/// leaves the page's sheets and Shield's independent element hiding intact.
pub fn update_script(url: &str, private: bool, old: &Styles, new: &Styles) -> Option<String> {
    if private {
        return None;
    }
    let key = origin(url)?;
    let css = new.get(&key);
    if css == old.get(&key) {
        return None;
    }
    let origin = serde_json::to_string(&key).ok()?;
    let css = serde_json::to_string(&css).ok()?;
    Some(format!(
        r#"(() => {{
      if (window !== top || location.origin !== {origin}) return;
      const key = Symbol.for('omasium.userStyles'), css = {css};
      const next = document.adoptedStyleSheets.filter(s => s !== document[key]);
      if (css) {{
        const sheet = new CSSStyleSheet();
        sheet.replaceSync(css);
        next.push(sheet);
        document[key] = sheet;
      }} else {{ delete document[key]; }}
      document.adoptedStyleSheets = next;
    }})()"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_origin_scope_and_reset() {
        let old = Styles::new();
        let rules = Styles::from([
            ("https://example.org".into(), "p{color:red}".into()),
            ("https://extra.org".into(), "p{color:purple}".into()),
        ]);
        let url = "https://example.org:443/page";
        let script = update_script(url, false, &old, &rules).unwrap();
        assert!(script.contains("red") && !script.contains("purple"));
        assert!(update_script(url, true, &old, &rules).is_none());
        assert!(update_script(url, false, &rules, &rules).is_none());
        assert!(
            update_script(url, false, &rules, &old)
                .unwrap()
                .contains("css = null")
        );
        for other in [
            "https://sub.example.org",
            "https://example.org:444",
            "http://example.org",
            "omasium://start",
        ] {
            assert!(update_script(other, false, &old, &rules).is_none());
        }
    }

    #[test]
    fn file_is_optional_and_invalid_rules_never_widen_scope() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).unwrap().is_empty());
        let file = dir.path().join("styles.json");
        for bad in [
            "*",
            "https://example.org/private",
            "https://user@example.org",
            "file:///",
        ] {
            std::fs::write(
                &file,
                serde_json::to_vec(&Styles::from([(bad.into(), "p{}".into())])).unwrap(),
            )
            .unwrap();
            assert!(load(dir.path()).is_err());
        }
    }
}

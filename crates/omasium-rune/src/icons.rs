//! Chrome icons: 24-unit stroke paths, tinted by the text colour.
use rune::Icon;

macro_rules! stroke {
    ($name:literal, $body:literal) => {
        Icon::svg(
            $name,
            concat!(
                r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">"#,
                $body,
                "</svg>"
            ),
        )
    };
}

pub static BACK: Icon = stroke!("back", r#"<path d="M15 5l-7 7 7 7"/>"#);
pub static FORWARD: Icon = stroke!("forward", r#"<path d="M9 5l7 7-7 7"/>"#);
pub static RELOAD: Icon = stroke!(
    "reload",
    r#"<path d="M20 12a8 8 0 1 1-2.6-5.9L20 8.5"/><path d="M20 3.5v5h-5"/>"#
);
pub static STOP: Icon = stroke!("stop", r#"<path d="M6 6l12 12M18 6L6 18"/>"#);
pub static PLUS: Icon = stroke!("plus", r#"<path d="M12 5v14M5 12h14"/>"#);
pub static SEARCH: Icon = stroke!(
    "search",
    r#"<circle cx="11" cy="11" r="6.5"/><path d="M20 20l-4.2-4.2"/>"#
);
pub static LOCK: Icon = stroke!(
    "lock",
    r#"<rect x="5" y="11" width="14" height="9" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/>"#
);
pub static WARNING: Icon = stroke!(
    "warning",
    r#"<path d="M12 4l9 16H3L12 4z"/><path d="M12 10v4"/><path d="M12 17v.01"/>"#
);
pub static SIDEBAR: Icon = stroke!(
    "sidebar",
    r#"<rect x="3.5" y="4.5" width="17" height="15" rx="3"/><path d="M9.5 4.5v15"/>"#
);
pub static GLOBE: Icon = stroke!(
    "globe",
    r#"<circle cx="12" cy="12" r="8.5"/><path d="M3.5 12h17"/><path d="M12 3.5c5 5 5 12 0 17c-5-5-5-12 0-17z"/>"#
);
pub static ENTER: Icon = stroke!(
    "enter",
    r#"<path d="M20 6v5a3 3 0 0 1-3 3H5"/><path d="M9 10l-4 4 4 4"/>"#
);

//! The Rune shell's own look, laid over what the views in `crates/omasium` ask for.
//!
//! Those views are drawn in hairline boxes. Here one quiet surface holds the page's card, edges are
//! hints of light instead of lines, and what is chosen is marked by one highlight that moves. The
//! rules below go by what an element is, so that new views follow without being named; ids are only
//! used where a view needs something of its own. `OMASIUM_RUNE_LOOK=plain` goes without all of it,
//! for comparing the two shells pixel by pixel.
use std::any::Any;
use std::hash::{DefaultHasher, Hash, Hasher};

use gpui::look::{Entrance, Look, Part};
use gpui::rune::tok::motion::SNAP;
use gpui::rune::{Edge, el};
use gpui::{
    App, Background, ElementId, Hsla, IntoElement, JustifyContent, Length, Overflow, Role,
    SharedString, StyleRefinement, native, rgb,
};

use crate::Theme;
use crate::shell::rail::RailDragItem;

pub fn install() {
    if std::env::var_os("OMASIUM_RUNE_LOOK").is_some_and(|look| look == "plain") {
        return;
    }
    gpui::look::install(Look {
        restyle,
        identity,
        entrances: &[
            ("browser-rail", Entrance::Slide(Edge::Leading)),
            ("browser-right-panel", Entrance::Slide(Edge::Trailing)),
            ("shell-status-toast", Entrance::Rise),
            ("find-in-page-bar", Entrance::Drop),
        ],
        page_inset: GUTTER,
        page_radius: CORNER,
    });
}

/// The rail numbers its rows, so a row has to be told by the tab it is for.
fn identity(dragged: &dyn Any) -> Option<(&'static str, u64)> {
    Some(match dragged.downcast_ref()? {
        RailDragItem::Tab { tab_id, .. } => ("tab", hash(tab_id)),
        RailDragItem::Pin { pin_id, .. } => ("pin", hash(pin_id)),
    })
}
fn hash(id: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    hasher.finish()
}

/// The space between the page's card and what is around it.
const GUTTER: f32 = 6.0;
/// The corners of that card.
const CORNER: f32 = 10.0;
/// `TOP_BAR_HEIGHT`, and what it is here.
const BAR: (f32, f32) = (30.0, 32.0);
/// The size of a button in the bar.
const BUTTON: f32 = 24.0;
/// Where the icons in the rail start, so that they and the bar's line up.
const ICONS: f32 = 11.0;

/// Views that take the page's place, and its card.
const PAGES: &[&str] = &[
    "settings-page",
    "archive-full-page",
    "overview-full-page",
    "native-page",
    "reader-viewport",
];
/// Choices of one out of several, by the id their options share.
const CHOICES: &[&str] = &[
    "rail-tab",
    "rail-pin",
    "palette-row",
    "mru-row",
    "ctx-menu-row",
    "settings-nav",
    "settings-ws-place",
    "settings-ram-preset",
    "archive-row",
    "overview-filter",
    "panel-tab",
    "site-presentation",
    "shield-mode",
    "ws-row",
];

struct Colors {
    accent: Hsla,
    background: Hsla,
    chrome: Hsla,
    hairline: Hsla,
    border: Hsla,
    selection: Hsla,
    hover: Hsla,
    muted: Hsla,
    ink: Hsla,
    light: bool,
}
impl Colors {
    fn of(theme: &Theme) -> Self {
        let c = |hex| Hsla::from(rgb(hex));
        Self {
            accent: c(theme.accent),
            background: c(theme.background),
            chrome: c(theme.field),
            hairline: c(theme.hairline),
            border: c(theme.border),
            selection: c(theme.selection),
            hover: c(theme.hover_fill()),
            muted: c(theme.muted),
            ink: c(theme.foreground),
            light: theme.is_light(),
        }
    }
    /// Edges and dividers: there when looked for.
    fn line(&self) -> Hsla {
        self.ink.alpha(if self.light { 0.11 } else { 0.08 })
    }
    fn hovered(&self) -> Hsla {
        self.ink.alpha(if self.light { 0.05 } else { 0.06 })
    }
    /// What controls lie in.
    fn sunk(&self) -> Hsla {
        if self.light {
            self.ink.alpha(0.06)
        } else {
            self.chrome
        }
    }
    fn chosen(&self) -> Hsla {
        self.selection.alpha(if self.light { 0.75 } else { 0.62 })
    }
}

const NONE: Hsla = Hsla {
    h: 0.0,
    s: 0.0,
    l: 0.0,
    a: 0.0,
};

fn restyle(part: &mut Part, cx: &App) {
    let Some(theme) = cx.try_global::<Theme>() else {
        return;
    };
    let c = Colors::of(theme);
    let (name, numbered) = match part.id {
        Some(ElementId::Name(name)) => (&**name, false),
        Some(ElementId::Numbered(name, _)) => (&**name, true),
        _ => ("", false),
    };
    if part.role == Some(Role::Switch) {
        switch(part, &c);
        return;
    }
    choice(part, name, numbered, &c);
    surface(part.style, &c);
    if let Some(hover) = part.hover.as_deref_mut() {
        if hover.bg.is_some_and(|b| b.color() == c.hover) {
            hover.bg = Some(c.hovered().into());
        }
        if hover.border_color == Some(c.hairline) {
            hover.border_color = Some(c.line());
        }
    }
    sizes(part.style);
    named(part, name, theme, &c);
    if part.role == Some(Role::WebView) || PAGES.contains(&name) {
        part.framed = Some(c.chrome);
        part.style.bg.get_or_insert(c.background.into());
        for overflow in [&mut part.style.overflow_x, &mut part.style.overflow_y] {
            overflow.get_or_insert(Overflow::Hidden);
        }
    }
}

/// Options lose the fills, edges and bars that marked the chosen one. The highlight does that.
fn choice(part: &mut Part, name: &str, numbered: bool, c: &Colors) {
    let segment = numbered && name.starts_with("set-");
    if !segment && !CHOICES.contains(&name) {
        return;
    }
    let s = &mut *part.style;
    if s.bg
        .is_some_and(|b| [c.background, c.chrome].contains(&b.color()))
    {
        s.bg = None;
    }
    if s.border.iter().flatten().any(|w| *w > 0.0) && !s.border_color.is_some_and(danger) {
        s.border_color = Some(NONE);
    }
    // It would crop the highlight on its way in.
    (s.overflow_x, s.overflow_y) = (None, None);
    // Pins and tabs are one list.
    let of = if name == "rail-pin" { "rail-tab" } else { name };
    part.option_of = Some(SharedString::from(of.to_owned()));

    fn danger(edge: Hsla) -> bool {
        edge.s > 0.3 && !(0.08..0.95).contains(&edge.h)
    }
}

fn surface(s: &mut StyleRefinement, c: &Colors) {
    let edges = s.border.map(|w| w.unwrap_or(0.0) > 0.0);
    let round = s.radius.iter().flatten().any(|r| *r > 0.0);
    if edges.contains(&true) && [Some(c.hairline), Some(c.border)].contains(&s.border_color) {
        // A line along one side of a rounded box bends at its ends.
        let bent = round && edges.contains(&false);
        // A box to tick is nothing but its edge.
        let tick = s.width == s.height && matches!(s.width, Some(Length::Px(v)) if v <= 16.0);
        s.border_color = Some(match (bent, tick) {
            (true, _) => NONE,
            (_, true) => c.ink.alpha(0.4),
            _ => c.line(),
        });
    }
    let fill = s.bg.map(Background::color);
    let line = |v: Option<Length>| matches!(v, Some(Length::Px(v)) if v <= 1.0);
    if fill == Some(c.selection) {
        s.bg = Some(c.chosen().into());
    } else if fill == Some(c.hairline) && (line(s.width) || line(s.height)) {
        s.bg = Some(c.line().into());
    } else if fill == Some(c.accent)
        && (s.width == Some(px(3.0)) && s.absolute == Some(true)
            || s.width == Some(px(2.0)) && s.height == Some(px(14.0)))
    {
        // The bar beside a chosen row.
        s.bg = None;
    } else if s.padding == [Some(px(2.0)); 4] && edges == [true; 4] {
        // The track that segments lie in.
        s.bg = Some(c.sunk().into());
        s.border_color = Some(NONE);
    } else if fill == Some(c.chrome) && s.radius[0] == Some(8.0) && s.shadow.is_none() {
        // A card on a page of ours. Darker than the page it would be a hole in it.
        s.bg = Some(c.ink.alpha(0.035).into());
    }
}
const fn px(v: f32) -> Length {
    Length::Px(v)
}

/// Rounder corners, in step with each other: what is inside something has the smaller ones.
fn sizes(s: &mut StyleRefinement) {
    for r in s.radius.iter_mut().flatten() {
        *r = match *r {
            r if r <= 2.0 || r > 16.0 => r,
            r if r <= 4.0 => r + 2.0,
            r if r <= 6.0 => r + 2.0,
            _ if s.shadow.is_some() => 14.0,
            _ => 11.0,
        };
    }
    if s.height == Some(px(BAR.0)) && s.width == Some(Length::Fraction(1.0)) {
        s.height = Some(px(BAR.1));
    }
}

fn named(part: &mut Part, name: &str, theme: &Theme, c: &Colors) {
    let s = &mut *part.style;
    match name {
        "omasium-shell" => s.bg = Some(c.chrome.into()),
        "top-chrome-bar" => {
            s.border = [None; 4];
            s.padding[1] = Some(px(GUTTER));
            // Its first icon stands above those in the rail.
            s.padding[3] = Some(px(GUTTER + ICONS - (BUTTON - 14.0) / 2.0));
        }
        "rail-toggle"
        | "topbar-nav-back"
        | "topbar-nav-forward"
        | "topbar-nav-reload"
        | "topbar-archive-toggle"
        | "topbar-overview-toggle"
        | "search-trigger"
        | "right-panel-toggle" => {
            (s.width, s.height) = (Some(px(BUTTON)), Some(px(BUTTON)));
            s.radius = [Some(7.0); 4];
        }
        "workspace-chip"
        | "top-bar-audio-pill"
        | "restart-available"
        | "top-bar-download-pill"
        | "topbar-pinned-ext" => {
            s.height = Some(px(BUTTON));
            s.radius = [Some(8.0); 4];
        }
        "origin-pill-shell" => {
            s.height = Some(px(BUTTON));
            // Shares a narrow bar with the buttons on both sides instead of covering them.
            (s.width, s.basis, s.max_width) = (None, Some(px(0.0)), Some(px(520.0)));
            s.grow = Some(1.6);
            s.radius = [Some(8.0); 4];
            if s.border_color == Some(c.line()) {
                s.border_color = Some(NONE);
            }
        }
        "Page details"
        | "origin-shield-lowered"
        | "origin-zoom-pill"
        | "origin-reader-toggle"
        | "origin-styler-font"
        | "origin-styler-toggle" => {
            s.height = Some(px(20.0));
            s.radius = [Some(6.0); 4];
        }

        "browser-rail" | "browser-right-panel" if s.shadow.is_none() => s.border = [None; 4],
        // The handle lies over the end of the rows, so that they end a gutter before the page.
        "left-rail-resize-handle" => s.margin[3] = Some(px(-4.0)),
        "right-panel-resize-handle" => s.margin[1] = Some(px(-4.0)),
        "browser-rail-content" => {
            s.padding = [Some(px(2.0)), None, Some(px(GUTTER)), Some(px(GUTTER))]
        }
        "rail-workspace-switcher" => {
            s.border = [None; 4];
            s.padding[3] = Some(px(ICONS));
        }
        "rail-tab" | "rail-pin" => s.padding[3] = Some(px(ICONS - 8.0)),
        "rail-new-tab" => {
            s.height = Some(px(30.0));
            s.justify = Some(JustifyContent::Start);
            s.padding[3] = Some(px(ICONS));
            s.gap_x = Some(px(7.5));
            s.text.color = Some(c.muted);
            if let Some(hover) = part.hover.as_deref_mut() {
                hover.text.color = Some(c.ink);
            }
            part.children
                .push(SharedString::from("New tab").into_any_element());
        }
        "rail-footer" | "right-panel-tile-bar" | "split-pane-header" => s.border_color = Some(NONE),
        "footer-archive" | "footer-overview" | "footer-settings" | "footer-shortcuts" => {
            s.height = Some(px(BUTTON));
        }

        "panel-save" | "panel-pin" | "panel-reader" | "panel-copy-url" | "panel-devtools"
        | "panel-find" | "panel-source" | "panel-print-pdf" => {
            s.height = Some(px(50.0));
            // A line of text has more room under it than an icon has above.
            s.padding[0] = Some(px(5.0));
        }
        "settings-sidebar" | "overview-bar" => s.bg = None,
        "workspace-dropdown" | "download-popover" | "media-popover" => {
            if let Some(Length::Px(top)) = &mut s.inset[0] {
                *top += BAR.1 - BAR.0;
            }
        }
        // Both lie over a page, so over its card.
        "loading-viewport-placeholder" => {
            s.inset = [0.0, GUTTER, GUTTER, GUTTER].map(|v| Some(px(v)));
            s.radius = [Some(CORNER); 4];
        }
        "loading-progress-bar" => {
            (s.inset[1], s.inset[3]) = (Some(px(GUTTER + CORNER)), Some(px(GUTTER + CORNER)));
        }
        "find-in-page-bar" => s.inset[1] = Some(px(GUTTER + 10.0)),
        // The gap between two cards needs no line, and dragging it moves both.
        "split-pane-divider" => {
            s.bg = None;
            part.children.clear();
        }
        "shell-status-toast" => {
            s.inset[1] = Some(px(GUTTER + 14.0));
            s.inset[2] = Some(px(GUTTER + 14.0));
            (s.padding[0], s.padding[2]) = (Some(px(9.0)), Some(px(9.0)));
            (s.padding[1], s.padding[3]) = (Some(px(14.0)), Some(px(14.0)));
            s.radius = [Some(11.0); 4];
            s.border_color = Some(c.line());
            s.shadow = Some(theme.card_shadow());
        }
        "start-url-prompt" => {
            s.bg = Some(c.ink.alpha(0.045).into());
            s.border_color = Some(c.line());
            s.radius = [Some(12.0); 4];
        }
        "omasium-peek-bar" => {
            s.height = Some(px(BAR.1));
            s.border = [None; 4];
        }
        "omasium-pip-bar" | "devtools-drawer-header" => s.border_color = Some(NONE),
        _ => {}
    }
}

/// "On" and "Off" in a box, as the switch it stands for.
fn switch(part: &mut Part, c: &Colors) {
    const SIZE: (f32, f32) = (36.0, 21.0);
    const KNOB: f32 = 15.0;
    let on = part.style.bg.is_some_and(|b| b.color() == c.selection);
    part.label
        .get_or_insert(if on { "On" } else { "Off" }.into());
    let s = &mut *part.style;
    *s = StyleRefinement {
        width: Some(px(SIZE.0)),
        height: Some(px(SIZE.1)),
        cursor: s.cursor,
        radius: [Some(SIZE.1 / 2.0); 4],
        bg: Some(if on { c.accent } else { c.ink.alpha(0.16) }.into()),
        ..StyleRefinement::default()
    };
    if let Some(hover) = part.hover.as_deref_mut() {
        *hover = StyleRefinement {
            bg: Some(
                if on {
                    c.accent.alpha(0.88)
                } else {
                    c.ink.alpha(0.24)
                }
                .into(),
            ),
            ..StyleRefinement::default()
        };
    }
    let knob = if on || c.light { c.background } else { c.ink };
    part.children.clear();
    part.children.push(
        native(move |_| {
            let inset = (SIZE.1 - KNOB) / 2.0;
            let left = if on { SIZE.0 - KNOB - inset } else { inset };
            el().pin(Some(left), Some(inset), None, None)
                .size(KNOB, KNOB)
                .radius(KNOB / 2.0)
                .fill(gpui::rune_color(knob))
                .key("knob")
                .animated_changes()
                .motion(SNAP)
        })
        .into_any_element(),
    );
}

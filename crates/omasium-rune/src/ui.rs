//! The chrome. One quiet ground; the page is a card lying on it, and the address field lifts off
//! the page and becomes the panel you type in. Things that are the same thing keep one `matched`
//! id, so Rune moves them instead of swapping them.
use crate::icons;
use crate::page;
use crate::palette::Palette;
use crate::state::{Nav, Shell, host_of};
use omasium::PageBounds;
use omasium::frame_protocol::SurfaceKind;
use omasium::pointer::CursorKind;
use omasium_core::Tab;
use rune::tok::motion;
use rune::{
    Align, Color, Cursor, Cx, Drag, Edge, El, Icon, KeyEvent, Phase, PointerButton, PointerEvent,
    ScrollSpec, SurfaceFit, TextStyle, Transition, Tx, WheelEvent, col, el, icon, row, spacer,
    text, text_input,
};

const RAIL: f32 = 236.0;
const RAIL_FOLDED: f32 = 56.0;
const GUTTER: f32 = 8.0;
const BAR: f32 = 48.0;
const CARD_RADIUS: f32 = 12.0;
const ADDRESS_WIDTH: f32 = 440.0;

const LABEL: TextStyle = TextStyle::new(13.0, 450.0);
const STRONG: TextStyle = TextStyle::new(13.0, 550.0);
const SMALL: TextStyle = TextStyle::new(12.0, 450.0);
const FIELD: TextStyle = TextStyle::new(17.0, 450.0);
const TITLE: TextStyle = TextStyle::new(20.0, 600.0);

pub fn view(s: &Shell, cx: &mut Cx<Shell>) -> El {
    let p = &s.palette;
    cx.focus_ring(2.0, 2.0, p.accent);
    if s.fullscreen {
        return el().w_full().h_full().fill(Color::BLACK).child(web(s));
    }
    let main = col()
        .key("main")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .child(top_bar(s))
        .child(card(s));
    let mut root = el()
        .w_full()
        .h_full()
        .fill(p.ground)
        .color(p.text)
        .motion(motion::GLIDE)
        .child(row().w_full().h_full().child(rail(s)).child(main));
    if s.omnibox.is_some() {
        root = root.child(omnibox(s));
    }
    root
}

// --- Rail ---

fn rail(s: &Shell) -> El {
    let p = &s.palette;
    let folded = s.folded();
    let mut head = row()
        .key("rail-head")
        .w_full()
        .h(BAR)
        .center_y()
        .child(button(
            p,
            "toggle-rail",
            &icons::SIDEBAR,
            "Tabs  Ctrl+B",
            true,
            |s, _| s.toggle_rail(),
        ));
    if !folded {
        head = head.child(spacer()).child(new_tab(p));
    }
    let active = s.active_id();
    let rows = s
        .tab_ids()
        .iter()
        .filter_map(|&id| s.core.tab(id))
        .map(|tab| tab_row(s, tab, active == Some(tab.id), folded));
    col()
        .key("rail")
        .role("navigation")
        .label("Tabs")
        .w(if folded { RAIL_FOLDED } else { RAIL })
        .h_full()
        .px(GUTTER)
        .child(head)
        .child(
            col()
                .key("tabs")
                .role("tablist")
                .w_full()
                .grow(1.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .w_full()
                        .gap(2.0)
                        .children(rows)
                        .children(folded.then(|| new_tab(p))),
                ),
        )
}

fn new_tab(p: &Palette) -> El {
    button(
        p,
        "new-tab",
        &icons::PLUS,
        "New tab  Ctrl+T",
        true,
        |s, tx| s.open_omnibox(true, tx),
    )
}

fn tab_row(s: &Shell, tab: &Tab, active: bool, folded: bool) -> El {
    let p = &s.palette;
    let id = tab.id;
    let host = host_of(s.address(tab));
    let title = if tab.title.is_empty() {
        host
    } else {
        &tab.title
    };
    let hovered = s.hovered == Some(id);

    let mut line = row()
        .key(format!("tab-{id}"))
        .role("tab")
        .label(title)
        .checked(active)
        .w_full()
        .h(36.0)
        .px(10.0)
        .gap(10.0)
        .radius(10.0)
        .center_y()
        .transition(Transition::offset(-12.0, 0.0).combined(Transition::opacity()))
        .on_press(move |s: &mut Shell, tx: &mut Tx| {
            s.activate(id);
            s.focus_page(tx);
        })
        .on_hover_change(move |s: &mut Shell, inside, _| {
            if inside {
                s.hovered = Some(id);
            } else if s.hovered == Some(id) {
                s.hovered = None;
            }
        });
    if active {
        line = line.child(
            el().key("selected")
                .matched("selected-tab")
                .matched_in_place()
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .radius(10.0)
                .fill(p.panel)
                .border(1.0, p.hairline)
                .shadow(1.0, 4.0, p.shadow.alpha(0.18)),
        );
    } else {
        line = line.hover(p.well);
    }
    line = line.child(site_tile(s, tab, 18.0));
    if folded {
        return line.help(title.to_owned());
    }
    line = line.child(
        text(title.to_owned())
            .font(if active { STRONG } else { LABEL })
            .color(if active { p.text } else { p.dim })
            .grow(1.0)
            .min_w(0.0)
            .truncate(),
    );
    if hovered {
        line = line.child(
            el().key("close")
                .role("button")
                .label("Close tab")
                .size(20.0, 20.0)
                .radius(6.0)
                .center()
                .hover(p.well)
                .transition(Transition::opacity())
                .child(icon(&icons::STOP, 12.0).color(p.dim))
                .on_press(move |s: &mut Shell, tx: &mut Tx| s.close(id, tx)),
        );
    }
    line
}

/// The site's icon, or its initial on a colour of its own.
fn site_tile(s: &Shell, tab: &Tab, size: f32) -> El {
    let p = &s.palette;
    let favicon = s
        .view_of(tab)
        .and_then(|v| v.favicon.as_ref())
        .filter(|i| i.size().is_some());
    if let Some(image) = favicon {
        return el()
            .key("favicon")
            .size(size, size)
            .radius(4.0)
            .clip_rounded(4.0)
            .pixels_fit(image.pixels(), SurfaceFit::Fit);
    }
    let host = host_of(s.address(tab));
    let initial: String = host
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default();
    let tile = p.tile(host);
    el().key("monogram")
        .size(size, size)
        .radius(5.0)
        .center()
        .fill(tile.alpha(0.22))
        .child(
            text(initial)
                .font(TextStyle::new(size * 0.6, 700.0))
                .color(tile),
        )
}

// --- Top bar ---

fn top_bar(s: &Shell) -> El {
    let p = &s.palette;
    let tab = s.active();
    let view = tab.and_then(|t| s.view_of(t));
    let busy = view.is_some_and(|v| v.busy);
    let (reload, hint, act) = if busy {
        (&icons::STOP, "Stop", Nav::Stop)
    } else {
        (&icons::RELOAD, "Reload  Ctrl+R", Nav::Reload)
    };
    let nav = row()
        .key("nav")
        .w(112.0)
        .gap(2.0)
        .center_y()
        .child(button(
            p,
            "back",
            &icons::BACK,
            "Back  Alt+Left",
            view.is_some_and(|v| v.back),
            |s, _| {
                s.navigate(Nav::Back);
            },
        ))
        .child(button(
            p,
            "forward",
            &icons::FORWARD,
            "Forward  Alt+Right",
            view.is_some_and(|v| v.forward),
            |s, _| {
                s.navigate(Nav::Forward);
            },
        ))
        .child(button(
            p,
            "reload",
            reload,
            hint,
            tab.is_some(),
            move |s, _| s.navigate(act),
        ));
    row()
        .key("top-bar")
        .role("toolbar")
        .label("Page")
        .w_full()
        .h(BAR)
        .pr(GUTTER)
        .gap(GUTTER)
        .center_y()
        .child(nav)
        .child(
            row().grow(1.0).min_w(0.0).center().children(
                tab.filter(|_| s.omnibox.is_none())
                    .map(|tab| origin(s, tab)),
            ),
        )
        // The same width as the buttons, so the address sits in the middle of the page.
        .child(el().w(112.0).shrink())
}

/// Where the page is: the host first, the rest quiet.
fn origin(s: &Shell, tab: &Tab) -> El {
    let p = &s.palette;
    let address = s.address(tab);
    let host = host_of(address);
    let rest = address
        .split_once("://")
        .map_or(address, |(_, rest)| rest)
        .split_once('/')
        .map_or("", |(_, path)| path);
    let (mark, tint) = if address.starts_with("https://") {
        (&icons::LOCK, p.dim)
    } else if address.starts_with("http://") && !is_loopback(host) {
        (&icons::WARNING, p.danger)
    } else {
        (&icons::GLOBE, p.dim)
    };
    let mut pill = row()
        .key("origin")
        .matched("address")
        .role("button")
        .label(format!("Address: {address}"))
        .w_full()
        .max_w(ADDRESS_WIDTH)
        .h(32.0)
        .px(14.0)
        .gap(7.0)
        .radius(16.0)
        .center()
        .fill(p.well)
        .hover(p.well)
        .on_press(|s: &mut Shell, tx: &mut Tx| s.open_omnibox(false, tx))
        .child(icon(mark, 13.0).color(tint))
        .child(text(host.to_owned()).font(STRONG).color(p.text));
    if !rest.is_empty() {
        pill = pill.child(
            text(format!("/ {}", rest.trim_end_matches('/')))
                .font(LABEL)
                .color(p.faint)
                .min_w(0.0)
                .shrink()
                .truncate(),
        );
    }
    pill
}

/// This machine: nothing travels a network, so plain HTTP is no warning.
fn is_loopback(host: &str) -> bool {
    let name = host.rsplit_once(':').map_or(host, |(name, port)| {
        if port.bytes().all(|b| b.is_ascii_digit()) {
            name
        } else {
            host
        }
    });
    let name = name.trim_matches(['[', ']']);
    name == "localhost"
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn button(
    p: &Palette,
    key: &'static str,
    glyph: &'static Icon,
    hint: &'static str,
    enabled: bool,
    act: impl Fn(&mut Shell, &mut Tx) + 'static,
) -> El {
    let base = el()
        .key(key)
        .role("button")
        .label(hint.split("  ").next().unwrap_or(hint))
        .size(34.0, 34.0)
        .radius(10.0)
        .center()
        .child(icon(glyph, 17.0).color(if enabled { p.dim } else { p.faint.alpha(0.5) }));
    if !enabled {
        return base.disabled(true);
    }
    base.hover(p.well)
        .press_scale(0.94)
        .help(hint)
        .on_press(act)
}

// --- Page ---

fn card(s: &Shell) -> El {
    let p = &s.palette;
    let tab = s.active();
    let mut card = el()
        .key("card")
        // Measured here, not on the page, so the first tab is created at the size it will have.
        .on_layout_tx(|s: &mut Shell, rect, tx| s.page_laid_out(rect, tx.scale()))
        .w_full()
        .h_full()
        .radius(CARD_RADIUS)
        .clip_rounded(CARD_RADIUS)
        .fill(p.page)
        .shadow(2.0, 14.0, p.shadow);
    card = match tab {
        None => card.child(start_page(s)),
        Some(_) if s.engine_error.is_some() => card.child(notice(
            p,
            "The engine isn't running",
            s.engine_error.as_deref(),
            "Restart",
        )),
        Some(tab) => match s.view_of(tab).and_then(|v| v.error.as_deref()) {
            Some(error) => card.child(notice(p, "This page didn't load", Some(error), "Try again")),
            None => card.child(web(s)),
        },
    };
    if tab.and_then(|t| s.view_of(t)).is_some_and(|v| v.busy) {
        card = card.child(
            el().key("progress")
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .h(2.0)
                .fill(p.accent)
                .inert()
                .transition(Transition::reveal(Edge::Leading))
                .transition_motion(motion::CAMERA, motion::SETTLE_EXIT),
        );
    }
    // A page can share the ground's colour, so the edge is drawn over it.
    card = card.child(
        el().key("card-edge")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .radius(CARD_RADIUS)
            .border(1.0, p.hairline)
            .inert(),
    );
    el().key("card-frame")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .pr(GUTTER)
        .pb(GUTTER)
        .child(card)
}

/// The page itself: CEF's newest frame, and everything the pointer and keyboard do to it.
fn web(s: &Shell) -> El {
    let Some(tab) = s.active() else { return el() };
    let Some(view_id) = tab.view_id.map(|v| v.raw()) else {
        return el().key("page");
    };
    let view = s.views.get(&view_id);
    let mut page = el()
        .key("page")
        .role("document")
        .label(tab.title.clone())
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .native_surface(
            &s.surfaces.get(view_id, SurfaceKind::MainPage),
            SurfaceFit::Fill,
        )
        // One texel per pixel from the top left: while the card resizes, the last frame holds
        // still instead of stretching until one of the new size lands.
        .surface_anchor(Align::Start, Align::Start)
        .surface_unscaled(true)
        .focusable(true)
        .no_focus_ring()
        .cursor(view.map_or(Cursor::Default, |v| cursor(v.cursor)))
        .pointer_buttons([
            PointerButton::Secondary,
            PointerButton::Middle,
            PointerButton::Back,
            PointerButton::Forward,
        ])
        .on_pointer_move_local(|s: &mut Shell, at: PointerEvent, tx| {
            let mods = keys_flags(tx);
            s.page.with(|page| page.moved(at.x, at.y, mods));
            tx.live_only();
        })
        .on_hover_change(|s: &mut Shell, inside, tx| {
            if !inside {
                let mods = keys_flags(tx);
                s.page.with(|page| page.left(mods));
            }
            tx.live_only();
        })
        .on_drag(|s: &mut Shell, drag: &mut Drag, tx| {
            let mods = keys_flags(tx);
            let Some(button) = page::button(tx.button()) else {
                return;
            };
            match drag.phase {
                Phase::Down => {
                    if !s.page_focused {
                        tx.focus("page", false);
                    }
                    s.page.with(|page| page.pressed(drag, button, mods));
                }
                Phase::Move => s.page.with(|page| page.moved(drag.x, drag.y, mods)),
                Phase::Up => s.page.with(|page| page.released(drag, button, mods)),
            }
            tx.live_only();
        })
        .on_wheel(|s: &mut Shell, wheel: WheelEvent, tx| {
            let mods = keys_flags(tx);
            s.page.wheel(&wheel, mods);
            tx.live_only();
            true
        })
        .on_key(|s: &mut Shell, event: &KeyEvent, tx| s.page_key(event, true, tx))
        .on_key_up(|s: &mut Shell, event: &KeyEvent, tx| s.page_key(event, false, tx))
        .on_focus_change(|s: &mut Shell, focused, _| s.page_focus(focused));
    if let Some((popup, place)) = s.popup() {
        let clip = place.clip_rect;
        page = page.child(
            el().key("select-popup")
                .absolute(clip.x as f32, clip.y as f32)
                .size(clip.width as f32, clip.height as f32)
                .native_surface(&popup, SurfaceFit::Fill)
                .surface_anchor(Align::Start, Align::Start)
                .surface_unscaled(true)
                .shadow(6.0, 20.0, s.palette.shadow)
                .inert(),
        );
    }
    if let Some(view) = view.filter(|v| s.page_focused && v.ime.text_input_mode().is_editable()) {
        // Where the input method puts its candidates.
        let local = PageBounds::new(
            0.0,
            0.0,
            s.engine.layout.snapped.width,
            s.engine.layout.snapped.height,
        );
        let caret = view
            .ime
            .selected_text_range()
            .and_then(|(at, _)| view.ime.bounds_for_range(at, local));
        if let Some(caret) = caret {
            page = page.child(
                el().key("caret")
                    .ime_cursor()
                    .absolute(caret.x, caret.y)
                    .size(1.0, caret.height.max(1.0)),
            );
        }
    }
    page
}

fn keys_flags(tx: &Tx) -> u32 {
    crate::keys::modifiers(tx.mods(), false).to_cef_flags()
}

fn notice(p: &Palette, title: &str, reason: Option<&str>, action: &'static str) -> El {
    col()
        .key("notice")
        .role("alert")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .gap(8.0)
        .child(icon(&icons::WARNING, 28.0).color(p.danger))
        .child(text(title.to_owned()).font(TITLE).color(p.text))
        .children(reason.map(|r| text(r.to_owned()).font(LABEL).color(p.dim)))
        .child(
            el().key("retry")
                .role("button")
                .label(action)
                .h(34.0)
                .px(16.0)
                .radius(17.0)
                .center()
                .fill(p.accent)
                .hover(p.on_accent.alpha(0.12))
                .press_scale(0.97)
                .child(text(action).font(STRONG).color(p.on_accent))
                .on_press(|s: &mut Shell| s.navigate(Nav::Reload)),
        )
}

/// No tab open: one place to start, and the three keys worth knowing.
fn start_page(s: &Shell) -> El {
    let p = &s.palette;
    let mut page = col()
        .key("start")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .gap(22.0);
    let field = if s.omnibox.is_some() {
        el().key("start-space").w_full().max_w(520.0).h(48.0)
    } else {
        row()
            .key("start-field")
            .matched("address")
            .role("button")
            .label("Search or enter address")
            .w_full()
            .max_w(520.0)
            .h(48.0)
            .px(18.0)
            .gap(12.0)
            .radius(24.0)
            .center_y()
            .fill(p.well)
            .hover(p.well)
            .border(1.0, p.hairline)
            .on_press(|s: &mut Shell, tx: &mut Tx| s.open_omnibox(true, tx))
            .child(icon(&icons::SEARCH, 17.0).color(p.dim))
            .child(
                text("Search or enter address")
                    .font(TextStyle::new(15.0, 450.0))
                    .color(p.dim),
            )
    };
    page = page.child(row().w_full().px(32.0).center().child(field));
    let hint = |keys: &'static str, what: &'static str| {
        row()
            .gap(7.0)
            .center_y()
            .child(key_cap(p, keys))
            .child(text(what).font(SMALL).color(p.dim))
    };
    page.child(
        row()
            .gap(20.0)
            .child(hint("Ctrl T", "New tab"))
            .child(hint("Ctrl L", "Address"))
            .child(hint("Ctrl B", "Fold tabs")),
    )
}

fn key_cap(p: &Palette, keys: &'static str) -> El {
    el().px(7.0)
        .h(20.0)
        .radius(6.0)
        .center()
        .fill(p.well)
        .child(text(keys).font(TextStyle::new(11.0, 550.0)).color(p.dim))
}

// --- Address panel ---

fn omnibox(s: &Shell) -> El {
    let p = &s.palette;
    let Some(omnibox) = &s.omnibox else {
        return el();
    };
    let field = row()
        .key("field")
        .w_full()
        .h(56.0)
        .px(18.0)
        .gap(12.0)
        .center_y()
        .child(icon(&icons::SEARCH, 18.0).color(p.dim))
        .child(
            text_input(&omnibox.edit, FIELD.lh(28.0))
                .key("address")
                .label(if omnibox.new_tab {
                    "New tab address"
                } else {
                    "Address"
                })
                .single_line()
                .grow(1.0)
                .color(p.text)
                .caret_color(p.accent)
                .placeholder("Search or enter address", p.faint)
                .no_focus_ring()
                .on_edit(|s: &mut Shell| match &mut s.omnibox {
                    Some(omnibox) => {
                        omnibox.picked = None;
                        &mut omnibox.edit
                    }
                    // A last edit can arrive as the panel closes; it goes nowhere.
                    None => &mut s.spent_edit,
                })
                .on_submit(|s: &mut Shell, tx| s.submit(tx)),
        );
    let matches = s.matches();
    let mut panel = col()
        .key("omnibox")
        .matched("address")
        .role("dialog")
        .label("Address")
        .modal_tx(true, |s: &mut Shell, tx| s.close_omnibox(tx))
        .w_full()
        .max_w(620.0)
        .radius(18.0)
        .clip_rounded(18.0)
        .fill(p.panel.alpha(0.9))
        .backdrop_blur(28.0)
        .border(1.0, p.hairline)
        .shadow(18.0, 60.0, p.shadow)
        .child(field);
    if !matches.is_empty() {
        let rows = matches.iter().enumerate().filter_map(|(at, &id)| {
            Some(match_row(
                s,
                at,
                s.core.tab(id)?,
                omnibox.picked == Some(at),
            ))
        });
        panel = panel.child(el().w_full().h(1.0).fill(p.hairline)).child(
            col()
                .key("matches")
                .role("listbox")
                .label("Open tabs")
                .w_full()
                .padding(8.0)
                .children(rows),
        );
    }
    col()
        .key("omnibox-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        // Centred on the page, where the address was, not on the window.
        .pl(if s.folded() { RAIL_FOLDED } else { RAIL } + 24.0)
        .pr(24.0 + GUTTER)
        .pt(72.0)
        .center_y()
        .fill(Color::BLACK.alpha(if p.dark { 0.22 } else { 0.10 }))
        .transition(Transition::opacity())
        .child(panel)
}

fn match_row(s: &Shell, at: usize, tab: &Tab, picked: bool) -> El {
    let p = &s.palette;
    let id = tab.id;
    let mut line = row()
        .key(format!("match-{id}"))
        .role("option")
        .label(tab.title.clone())
        .checked(picked)
        .w_full()
        .h(42.0)
        .px(10.0)
        .gap(12.0)
        .radius(10.0)
        .center_y()
        .on_hover_change(move |s: &mut Shell, inside, _| {
            if let Some(omnibox) = s.omnibox.as_mut().filter(|_| inside) {
                omnibox.picked = Some(at);
            }
        })
        .on_press(move |s: &mut Shell, tx: &mut Tx| {
            s.omnibox = None;
            s.activate(id);
            s.focus_page(tx);
        });
    if picked {
        line = line.child(
            el().key("picked")
                .matched("picked-match")
                .matched_in_place()
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .radius(10.0)
                .fill(p.well),
        );
    }
    line = line
        .child(site_tile(s, tab, 20.0))
        .child(
            text(tab.title.clone())
                .font(LABEL)
                .color(p.text)
                .min_w(0.0)
                .shrink()
                .truncate(),
        )
        .child(
            text(host_of(s.address(tab)).to_owned())
                .font(SMALL)
                .color(p.dim),
        )
        .child(spacer());
    if picked {
        line = line.child(icon(&icons::ENTER, 14.0).color(p.dim));
    }
    line
}

fn cursor(kind: CursorKind) -> Cursor {
    match kind {
        CursorKind::Default | CursorKind::ContextMenu => Cursor::Default,
        CursorKind::Pointer => Cursor::Pointer,
        CursorKind::Text | CursorKind::VerticalText => Cursor::Text,
        CursorKind::Crosshair => Cursor::Crosshair,
        CursorKind::Grab => Cursor::Grab,
        CursorKind::Grabbing => Cursor::Grabbing,
        CursorKind::ResizeW => Cursor::ResizeW,
        CursorKind::ResizeE => Cursor::ResizeE,
        CursorKind::ResizeEW => Cursor::ResizeEw,
        CursorKind::ResizeN => Cursor::ResizeN,
        CursorKind::ResizeS => Cursor::ResizeS,
        CursorKind::ResizeNS => Cursor::ResizeNs,
        CursorKind::ResizeNWSE => Cursor::ResizeNwse,
        CursorKind::ResizeNESW => Cursor::ResizeNesw,
        CursorKind::ResizeCol => Cursor::ResizeColumn,
        CursorKind::ResizeRow => Cursor::ResizeRow,
        CursorKind::NotAllowed => Cursor::NotAllowed,
        CursorKind::Alias => Cursor::Alias,
        CursorKind::Copy => Cursor::Copy,
    }
}

#[cfg(test)]
mod tests {
    use super::is_loopback;

    #[test]
    fn only_this_machine_is_loopback() {
        for host in [
            "localhost",
            "localhost:3000",
            "127.0.0.1:80",
            "[::1]:8080",
            "[::1]",
        ] {
            assert!(is_loopback(host), "{host}");
        }
        for host in [
            "example.com",
            "127.0.0.1.evil.test",
            "10.0.0.1:80",
            "localhost.evil.test",
        ] {
            assert!(!is_loopback(host), "{host}");
        }
    }
}
